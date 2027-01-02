// AI agents: the coding agents on each machine, and whether they may use Legion.

import { html, useState } from '../../vendor/preact-htm.js';
import { agentTitle, joinNames, makeSure, principalRole, readFrom } from '../../lib/manage.js';
import { LONG_LINE, shortName } from '../../lib/format.js';
import { shortAccess } from '../../lib/settings.js';
import { UnreadNotice } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { Lines, OwnerSwitch } from '../connection-parts.js';
import { change, useChanges } from '../kept.js';
import { describeUnread, usePolicies, withAccess } from './access.js';
import { ChoiceList, FormSheet, Gaps, mayUse, useFleetRead, useRoles, Waiting } from './parts.js';

/** Adds or removes an agent. When the answer is lost, the agent's own list says whether it did. */
const register = (link, machine, tool, args) =>
  makeSure(
    machine,
    () => link.call(tool, args, { on: machine }),
    async () => {
      const { agents } = await readFrom(link, machine, 'agent.list');
      const { registered } = agents.find((a) => a.agent === args.agent);
      if (registered === 'unknown') throw registered;
      return (registered === 'yes') === (tool === 'agent.add');
    },
  );

export function AgentsScreen(props) {
  const { link, capsStore, snapshot, tools, technical, onRequestConfirm, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({ capsStore, machines, tool: 'agent.list', onRegisterRefresh });
  const [connecting, setConnecting] = useState(null);
  const changing = useChanges();

  if (waiting) return html`<div class="manage"><${Waiting}>Looking for agents…<//></div>`;

  const groups = [...reads]
    .filter(([, read]) => read.value)
    .map(([machine, read]) => ({ machine, agents: (read.value.agents || []).filter((a) => a.installed || a.registered === 'yes') }));
  const withAgents = groups.filter((g) => g.agents.length > 0);
  const without = groups.filter((g) => g.agents.length === 0).map((g) => g.machine);

  function disconnect(machine, agent) {
    onRequestConfirm({
      title: `Disconnect ${agentTitle(agent)} on ${shortName(machine)}?`,
      doing: `Disconnecting ${agentTitle(agent)} on ${shortName(machine)}`,
      summary: 'It can no longer use Legion. Sessions that are open keep it until they end.',
      confirmLabel: 'Disconnect',
      onConfirm: () => change(machine, `agent ${agent}`, () => register(link, machine, 'agent.remove', { agent })),
    });
  }

  return html`
    <div class="manage">
      ${withAgents.map(
        ({ machine, agents }) => html`
          <section key=${machine}>
            <h2 class="label"><${FileNameSingle} name=${machine} lines=${2} /></h2>
            <div class="list">
              ${agents.map((a) => {
                const connected = a.registered === 'yes';
                const action = connected ? 'agent.remove' : 'agent.add';
                const busy = Boolean(changing(machine, `agent ${a.agent}`));
                return html`
                  <div key=${a.agent} class="row">
                    <span class="body">
                      <span class="title">${agentTitle(a.agent)}</span>
                      <span class="sub wrap">${connected ? 'Uses Legion' : a.registered === 'no' ? 'Not connected' : 'Could not be asked'}</span>
                      ${technical && (a.detail || a.path) ? html`<span class="sub wrap mono" title=${a.path}>${a.detail || shortName(a.path, LONG_LINE)}</span>` : null}
                    </span>
                    ${mayUse(props, machine, action)
                      ? html`
                          <button type="button" class="btn small" disabled=${busy} aria-busy=${busy ? 'true' : undefined}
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
        ${withAgents.length > 0 && without.length > 0 ? html`<p>No agent on ${joinNames(without)}.</p>` : null}
      <//>
      ${connecting
        ? html`<${ConnectSheet} ...${connecting} machines=${machines} link=${link} tools=${tools} onClose=${() => setConnecting(null)} />`
        : null}
    </div>
  `;
}

function ConnectSheet({ machine, agent, machines, link, tools, onClose }) {
  const { roles, options, error, readRoles } = useRoles({ link, machine, tools });
  const [role, setRole] = useState(null);
  const [allowOwner, setAllowOwner] = useState(false);
  // Its name stays in the roles after it was disconnected, and the same agent on another machine
  // acts under it here too.
  const principal = `agent:${agent}`;
  const { policies, unread, waiting } = usePolicies({ link, machines });
  const many = machines.length > 1;
  const isKnown = policies.has(machine);
  const was = principalRole(policies.get(machine), principal);
  const has = roles?.find((r) => r.name === was)?.name;
  const chosen = role || has || roles?.[0]?.name || null;
  const strong = Boolean(roles?.find((r) => r.name === chosen)?.ownerStrength);
  const title = agentTitle(agent);
  const roleLabel = (name) => options.find((o) => o.value === name)?.label || shortAccess(name) || 'Other rights';
  // What it may do on another machine is not changed from here, so it is said where it differs.
  const elsewhere = [...policies].map(([m, text]) => [m, principalRole(text, principal)]).filter(([m, r]) => m !== machine && ![null, chosen].includes(r));
  const notes =
    chosen === 'owner'
      ? []
      : [
          was && was !== chosen && `So far: ${roleLabel(was)}.`,
          ...[...new Set(elsewhere.map(([, r]) => r))].map(
            (r) => `On ${joinNames(elsewhere.filter((e) => e[1] === r).map(([m]) => m))} it has: ${roleLabel(r)}.`,
          ),
          describeUnread(unread, 'it'),
          many && `This also counts for ${title} on your other machines when it works on ${shortName(machine)}.`,
        ].filter(Boolean);
  return html`
    <${FormSheet}
      title=${`What may ${title} do?`}
      doing=${`Connecting ${title} on ${shortName(machine)}`}
      submit="Connect"
      ready=${Boolean(chosen && isKnown && !waiting && (!strong || allowOwner))}
      onClose=${onClose}
      onSubmit=${async () => {
        const as = chosen === 'owner' ? 'owner' : principal;
        const taken = { message: `The roles on ${machine} changed meanwhile.`, hint: 'Close this and connect it again.' };
        await change(machine, `agent ${agent}`, () =>
          withAccess({ link, machine, principal: as, role: chosen, was, taken }, () =>
            register(link, machine, 'agent.add', { agent, as, ...(strong ? { allow_owner: true } : {}) }),
          ),
        );
      }}
    >
      ${error
        ? html`<${UnreadNotice} error=${error} onRetry=${readRoles} />`
        : roles && roles.length === 0
          ? html`<p>Only an owner can connect an agent.</p>`
          : roles && isKnown
            ? html`
                <${ChoiceList} label=${chosen === 'owner' && many ? 'On every machine' : `On ${shortName(machine)}`} options=${options} value=${chosen}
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
