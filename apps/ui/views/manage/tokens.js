// Access tokens, which open Legion in a browser or over HTTP.

import { html, useState } from '../../vendor/preact-htm.js';
import { describeTokenExpiry, describeTokenRights } from '../../lib/manage.js';
import { formatRelativeTime } from '../../lib/format.js';
import { CopyButton, Notice, QrCode, Sheet } from '../common.js';
import { OwnerSwitch } from '../connection-parts.js';
import { readPrincipalRoles, withAccess } from './access.js';
import { ChoiceList, FormSheet, Gaps, mayUse, SelectField, TextField, useFleetRead, useRoles, Waiting } from './parts.js';

const LASTS = [
  { value: '30', label: '30 days' },
  { value: '365', label: 'A year' },
  { value: '', label: 'Always' },
];

export function TokensScreen(props) {
  const { link, capsStore, snapshot, nodeInfo, tools, onRequestConfirm, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({ capsStore, machines, tool: 'token.list', onRegisterRefresh });
  const [adding, setAdding] = useState(false);
  const [made, setMade] = useState(null);

  if (waiting) return html`<div class="manage"><${Waiting}>Reading the tokens…<//></div>`;

  const groups = [...reads]
    .map(([machine, read]) => ({ machine, tokens: read.value?.tokens || [] }))
    .filter((g) => g.tokens.length > 0);
  const empty = groups.length === 0 && [...reads.values()].some((r) => r.value);
  // Making one sets what its name may do, so it waits until the names a machine already has are known.
  const places = [...reads].filter(([m, read]) => read.value && mayUse(props, m, 'token.add')).map(([m]) => m);

  function remove(machine, token) {
    onRequestConfirm({
      title: `Remove ${token.name}?`,
      summary: `Every browser that uses it is signed out of ${machine}.`,
      confirmLabel: 'Remove',
      async onConfirm() {
        await link.call('token.remove', { name: token.name }, { on: machine });
        await reload([machine]);
      },
    });
  }

  return html`
    <div class="manage">
      ${groups.map(
        ({ machine, tokens }) => html`
          <section key=${machine}>
            <p class="label">${machine}</p>
            <div class="list">
              ${tokens.map(
                (t) => html`
                  <div key=${t.name} class="row">
                    <span class="body">
                      <span class="title">${t.name}</span>
                      <span class="sub wrap">
                        <span class=${t.expired ? 'manage-late' : ''}>${describeTokenExpiry(t)}</span>${describeTokenRights(t) ? `, ${describeTokenRights(t)}` : ''}${t.created ? `, made ${formatRelativeTime(t.created)}` : ''}
                      </span>
                    </span>
                    ${mayUse(props, machine, 'token.remove')
                      ? html`<button type="button" class="btn small" aria-label=${`Remove ${t.name} on ${machine}`} onClick=${() => remove(machine, t)}>Remove</button>`
                      : null}
                  </div>
                `,
              )}
            </div>
          </section>
        `,
      )}
      ${empty
        ? html`<div class="empty">A token signs a browser in where the app cannot run.</div>`
        : null}
      ${places.length > 0
        ? html`<div class=${empty ? 'manage-actions centred' : 'manage-actions'}>
            <button type="button" class="btn primary" onClick=${() => setAdding(true)}>Make a token</button>
          </div>`
        : null}
      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload} />
      ${adding
        ? html`<${TokenForm} link=${link} tools=${tools} places=${places} many=${machines.length > 1} node=${nodeInfo?.node}
            taken=${Object.fromEntries(groups.map((g) => [g.machine, g.tokens.map((t) => t.name)]))}
            onClose=${() => setAdding(false)}
            onDone=${(machine, token) => {
              setAdding(false);
              setMade({ machine, ...token });
              reload([machine]);
            }} />`
        : null}
      ${made ? html`<${TokenSheet} made=${made} here=${link.kind === 'http' && made.machine === nodeInfo?.node} onClose=${() => setMade(null)} />` : null}
    </div>
  `;
}

function TokenForm({ link, tools, places, many, node, taken, onClose, onDone }) {
  const [machine, setMachine] = useState(places.includes(node) ? node : places[0]);
  const [name, setName] = useState('');
  const [lasts, setLasts] = useState('30');
  const [role, setRole] = useState(null);
  const [allowOwner, setAllowOwner] = useState(false);
  const { roles, options, error, readRoles } = useRoles({ link, machine, tools });
  const chosen = (roles || []).some((r) => r.name === role) ? role : roles?.[0]?.name || null;
  const strong = Boolean(roles?.find((r) => r.name === chosen)?.ownerStrength);
  const problem = (taken[machine] || []).includes(name) ? `${machine} already has a token called ${name}` : null;

  return html`
    <${FormSheet}
      title="Make a token"
      submit="Make it"
      ready=${Boolean(name && chosen && !problem && (!strong || allowOwner))}
      onClose=${onClose}
      onSubmit=${async () => {
        // The name as it is: another token's would share, or change, what that one may do.
        const principal = chosen === 'owner' ? 'owner' : `token:${name}`;
        const args = { name, principal };
        if (lasts) args.expires_days = Number(lasts);
        if (strong) args.allow_owner = true;
        const used = (m) => ({ code: 'conflict', message: `${name} was used on ${m} before, with other rights.`, hint: 'Choose another name.', machine: m });
        for (const [m, has] of await readPrincipalRoles(link, chosen === 'owner' ? [] : places, principal)) if (has !== chosen) throw used(m);
        const made = await withAccess({ link, machine, principal, role: chosen, taken: used(machine) }, () => link.call('token.add', args, { on: machine }));
        onDone(machine, made);
      }}
    >
      <${TextField} label="Name" value=${name} placeholder="work-laptop" problem=${problem}
        onInput=${(v) => setName(v.toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^[-_]+/, ''))} />
      <${SelectField} label="Opens" value=${machine} options=${places.map((m) => ({ value: m, label: m }))} onChange=${(next) => {
          setMachine(next);
          setAllowOwner(false);
        }} />
      <div class="field">
        <span id="token-lasts">Works for</span>
        <div class="seg" role="group" aria-labelledby="token-lasts">
          ${LASTS.map(
            (o) => html`<button key=${o.value} type="button" aria-pressed=${String(lasts === o.value)} onClick=${() => setLasts(o.value)}>${o.label}</button>`,
          )}
        </div>
      </div>
      ${error
        ? html`<${Notice} error=${error} onRetry=${readRoles} />`
        : roles?.length === 0
          ? html`<p>Only an owner can make a token.</p>`
          : roles
          ? html`
              <${ChoiceList} label=${chosen === 'owner' && many ? 'On every machine it may' : `On ${machine} it may`} options=${options} value=${chosen} onChange=${(next) => {
                setRole(next);
                setAllowOwner(false);
              }} />
              ${strong ? html`<${OwnerSwitch} checked=${allowOwner} onChange=${setAllowOwner} />` : null}
            `
          : html`<${Waiting}>Reading the roles…<//>`}
    <//>
  `;
}

// The only time the token is ever shown, so nothing but Done puts it away.
function TokenSheet({ made, here, onClose }) {
  const address = here ? `${window.location.origin}/#token=${encodeURIComponent(made.token)}` : null;
  return html`
    <${Sheet} title=${`${made.name} is made`} onClose=${() => {}} className="manage-sheet">
      <p>Copy it now. It is not shown again, and whoever has it gets in.</p>
      ${address ? html`<${QrCode} text=${address} label="Opens Legion signed in" />` : null}
      <pre class="out wrap manage-secret">${made.token}</pre>
      <div class="actions">
        <${CopyButton} text=${made.token} label="Copy the token" />
        ${address ? html`<${CopyButton} text=${address} label="Copy a link that signs in" />` : null}
        <button type="button" class="btn primary" onClick=${onClose}>Done</button>
      </div>
    <//>
  `;
}
