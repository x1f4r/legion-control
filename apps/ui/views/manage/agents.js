// AI agents: the coding agents on each machine, and whether they may use Legion.

import { html, useState } from '../../vendor/preact-htm.js';
import { agentTitle } from '../../lib/manage.js';
import { Notice } from '../common.js';
import { grantRole } from './access.js';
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
        ? html`<${ConnectSheet} ...${connecting} link=${link} tools=${tools} onClose=${() => setConnecting(null)}
            onDone=${() => {
              setConnecting(null);
              reload([connecting.machine]);
            }} />`
        : null}
    </div>
  `;
}

function ConnectSheet({ machine, agent, link, tools, onClose, onDone }) {
  const { roles, options, error, readRoles } = useRoles({ link, machine, tools });
  const [role, setRole] = useState(null);
  const chosen = role || roles?.[0]?.name || null;
  return html`
    <${FormSheet}
      title=${`What may ${agentTitle(agent)} do?`}
      submit="Connect"
      ready=${Boolean(chosen)}
      onClose=${onClose}
      onSubmit=${async () => {
        const principal = await grantRole(link, machine, 'agent', agent, chosen);
        const strong = principal === 'owner' || roles.find((r) => r.name === chosen)?.ownerStrength;
        await link.call('agent.add', { agent, as: principal, ...(strong ? { allow_owner: true } : {}) }, { on: machine });
        onDone();
      }}
    >
      ${error
        ? html`<${Notice} error=${error} onRetry=${readRoles} />`
        : roles && roles.length === 0
          ? html`<p>Only an owner can connect an agent.</p>`
          : roles
            ? html`<${ChoiceList} label=${`On ${machine}, and through it on the others`} options=${options} value=${chosen} onChange=${setRole} />`
            : html`<${Waiting}>Reading the roles…<//>`}
    <//>
  `;
}
