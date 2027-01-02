// Access tokens, which open Legion in a browser or over HTTP.

import { html, useState } from '../../vendor/preact-htm.js';
import { describeTokenExpiry, describeTokenRights, makeSure, principalRole, readFrom } from '../../lib/manage.js';
import { formatRelativeTime, shortName } from '../../lib/format.js';
import { Choices, CopyButton, QrCode, Sheet, UnreadNotice } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { OwnerSwitch } from '../connection-parts.js';
import { change, keepState, say, useChanges } from '../kept.js';
import { describeUnread, usePolicies, withAccess } from './access.js';
import { ChoiceList, FormSheet, Gaps, mayUse, namesNow, SelectField, TextField, useFleetRead, useRoles, Waiting } from './parts.js';

const LASTS = [
  { value: '30', label: '30 days' },
  { value: '365', label: 'A year' },
  { value: '', label: 'Always' },
];

/**
 * The token that was just made, by who made it: nobody can read it again, so it waits until they put
 * it away, and no other one is made before.
 */
const fresh = keepState();
/** What `useChanges` knows a token that is being made by, as its name is in no list yet. */
const NEW = 'new token';

/** Whether `machine` has a token called `name`. */
const hasToken = async (link, machine, name) =>
  (await readFrom(link, machine, 'token.list')).tokens.some((t) => t.name === name);

export function TokensScreen(props) {
  const { link, capsStore, snapshot, nodeInfo, tools, onRequestConfirm, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({ capsStore, machines, tool: 'token.list', onRegisterRefresh });
  const [adding, setAdding] = useState(false);
  const me = nodeInfo?.whoami?.principal;
  const { made = null } = fresh.use(me, (state) => Boolean(state.made));
  const changing = useChanges();

  if (waiting) return html`<div class="manage"><${Waiting}>Reading the tokens…<//></div>`;

  const groups = [...reads]
    .map(([machine, read]) => ({ machine, tokens: read.value?.tokens || [] }))
    .filter((g) => g.tokens.length > 0);
  // Behind a sheet of its own the button stays as it is, as the focus goes back to it.
  const isMaking = !adding && !made && machines.some((m) => changing(m.name, NEW));
  const empty = groups.length === 0 && [...reads.values()].some((r) => r.value);
  // Making one sets what its name may do, so it waits until the names a machine already has are known.
  const places = machines.map((m) => m.name).filter((m) => reads.get(m)?.value && mayUse(props, m, 'token.add'));

  function remove(machine, token) {
    onRequestConfirm({
      title: `Remove ${shortName(token.name)}?`,
      doing: `Removing ${shortName(token.name)} from ${shortName(machine)}`,
      summary: `Every browser that uses it is signed out of ${shortName(machine)}.`,
      confirmLabel: 'Remove',
      onConfirm: () =>
        change(machine, `token ${token.name}`, () =>
          makeSure(
            machine,
            () => link.call('token.remove', { name: token.name }, { on: machine }),
            async () => !(await hasToken(link, machine, token.name)),
          ),
        ),
    });
  }

  /** Has `work` make a token, and shows it at once: whatever else goes wrong, it is shown only now. */
  const make = (machine, name, work) =>
    change(machine, NEW, async () => {
      const token = await work();
      setAdding(false);
      fresh.patch(me, { made: { machine, ...token } });
      if (!fresh.watched(me)) say(`${name} is made. Copy it under Access tokens.`);
    });

  return html`
    <div class="manage">
      ${groups.map(
        ({ machine, tokens }) => html`
          <section key=${machine}>
            <h2 class="label"><${FileNameSingle} name=${machine} lines=${2} /></h2>
            <div class="list">
              ${tokens.map(
                (t) => html`
                  <div key=${t.name} class="row">
                    <span class="body">
                      <${FileNameSingle} className="title fn-title" name=${t.name} lines=${2} />
                      <span class="sub wrap">
                        <span class=${t.expired ? 'manage-late' : ''}>${describeTokenExpiry(t)}</span>${describeTokenRights(t) ? `, ${describeTokenRights(t)}` : ''}${t.created ? `, made ${formatRelativeTime(t.created)}` : ''}
                      </span>
                    </span>
                    ${mayUse(props, machine, 'token.remove')
                      ? html`<button type="button" class="btn small" disabled=${Boolean(changing(machine, `token ${t.name}`))} aria-label=${`Remove ${t.name} on ${machine}`} onClick=${() => remove(machine, t)}>Remove</button>`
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
            <button type="button" class="btn primary" disabled=${isMaking} aria-busy=${isMaking ? 'true' : undefined} onClick=${() => setAdding(true)}>Make a token</button>
          </div>`
        : null}
      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload} />
      ${adding
        ? html`<${TokenForm} link=${link} tools=${tools} places=${places} machines=${machines} node=${nodeInfo?.node}
            taken=${(name) => namesNow(reads.get(name), 'tokens')}
            onClose=${() => setAdding(false)} onMake=${make} />`
        : null}
      ${made ? html`<${TokenSheet} made=${made} here=${link.kind === 'http' && made.machine === nodeInfo?.node} onClose=${() => fresh.patch(me, { made: null })} />` : null}
    </div>
  `;
}

function TokenForm({ link, tools, places, machines, node, taken, onClose, onMake }) {
  const [machine, setMachine] = useState(places.includes(node) ? node : places[0]);
  const [name, setName] = useState('');
  const [lasts, setLasts] = useState('30');
  const [role, setRole] = useState(null);
  const [allowOwner, setAllowOwner] = useState(false);
  const { roles, options, error, readRoles } = useRoles({ link, machine, tools });
  const { policies, unread, waiting } = usePolicies({ link, machines });
  const many = machines.length > 1;
  const chosen = (roles || []).some((r) => r.name === role) ? role : roles?.[0]?.name || null;
  const strong = Boolean(roles?.find((r) => r.name === chosen)?.ownerStrength);
  const problem = taken(machine).includes(name) ? `${machine} already has a token called ${name}` : null;

  return html`
    <${FormSheet}
      title="Make a token"
      doing=${`Making ${shortName(name)} on ${shortName(machine)}`}
      submit="Make it"
      quiet=${true}
      ready=${Boolean(name && chosen && !problem && !waiting && (!strong || allowOwner))}
      onClose=${onClose}
      onSubmit=${() => onMake(machine, name, async () => {
        // The name as it is: another token's would share, or change, what that one may do.
        const principal = chosen === 'owner' ? 'owner' : `token:${name}`;
        const args = { name, principal };
        if (lasts) args.expires_days = Number(lasts);
        if (strong) args.allow_owner = true;
        const used = (m) => ({ code: 'conflict', message: `${name} was used on ${m} before, with other rights.`, hint: 'Choose another name.', machine: m });
        for (const [m, text] of chosen === 'owner' ? [] : policies) if (![null, chosen].includes(principalRole(text, principal))) throw used(m);
        const made = await withAccess({ link, machine, principal, role: chosen, taken: used(machine) }, () =>
          makeSure(
            machine,
            () => link.call('token.add', args, { on: machine }),
            async () => (await hasToken(link, machine, name)) && {},
          ),
        );
        if (!made.token) throw { code: 'failed', message: `${name} was made on ${machine}, but the token itself did not arrive. Remove it and make another one.`, hint: null, machine, unsure: true };
        return made;
      })}
    >
      <${TextField} label="Name" value=${name} placeholder="work-laptop" problem=${problem}
        onInput=${(v) => setName(v.toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^[-_]+/, ''))} />
      <${SelectField} label="Opens" value=${machine} options=${places.map((m) => ({ value: m, label: m }))} onChange=${(next) => {
          setMachine(next);
          setAllowOwner(false);
        }} />
      <div class="field">
        <span id="token-lasts">Works for</span>
        <${Choices} className="seg" aria-labelledby="token-lasts" options=${LASTS} value=${lasts} onChange=${setLasts} />
      </div>
      ${error
        ? html`<${UnreadNotice} error=${error} onRetry=${readRoles} />`
        : roles?.length === 0
          ? html`<p>Only an owner can make a token.</p>`
          : roles
          ? html`
              <${ChoiceList} label=${chosen === 'owner' && many ? 'On every machine it may' : `On ${shortName(machine)} it may`} options=${options} value=${chosen} onChange=${(next) => {
                setRole(next);
                setAllowOwner(false);
              }} />
              ${strong ? html`<${OwnerSwitch} checked=${allowOwner} onChange=${setAllowOwner} />` : null}
              ${chosen !== 'owner' && unread.length ? html`<p class="hint">${describeUnread(unread, 'this name')}</p>` : null}
            `
          : html`<${Waiting}>Reading the roles…<//>`}
    <//>
  `;
}

// The only time the token is ever shown, so nothing but Done puts it away.
function TokenSheet({ made, here, onClose }) {
  const address = here ? `${window.location.origin}/#token=${encodeURIComponent(made.token)}` : null;
  return html`
    <${Sheet} title=${`${shortName(made.name)} is made`} onClose=${() => {}} className="manage-sheet">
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
