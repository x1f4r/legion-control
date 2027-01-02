// Add a machine: the ones Tailscale knows first, then any address. Also where a machine's address
// and wake address are changed, and where it leaves the fleet.

import { html, useEffect, useLayoutEffect, useRef, useState } from '../../vendor/preact-htm.js';
import { canJoinFleet, LONG_MS, machineProblems, makeSure, nameFromAddress, readFrom, readMachineEntry, toMachineName } from '../../lib/manage.js';
import { LONG_LINE, shortName } from '../../lib/format.js';
import { leaveScreen } from '../../lib/history.js';
import { routeHref } from '../../lib/route.js';
import { MachineName, Notice, Sheet, UnreadNotice, useCutOff } from '../common.js';
import { change, keepState, say, useChanges, useReadAgain } from '../kept.js';
import { FormSheet, TextField, Waiting } from './parts.js';

const MACHINE_ACTION = 'add-machine';

export function AddMachineScreen({ item = null, link, nodeInfo, allowedSet, onRequestConfirm, onRegisterRefresh, onRefreshFleet }) {
  const node = nodeInfo?.node;
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);
  const [listed, setListed] = useState(null);
  const [found, setFound] = useState(null);
  const [findError, setFindError] = useState(null);
  const [error, setError] = useState(null);
  const [form, setForm] = useState(null);
  const [joining, setJoining] = useState(null);
  const joined = joins.use(HERE, (all) => Object.values(all).some(isJoining));
  const cutOff = useCutOff();
  const alive = useRef(true);
  // The machine pressed last, which is the one whose sheet opens.
  const asked = useRef(null);
  const [opening, setOpening] = useState(null);
  const askFor = (name) => setOpening((asked.current = name));
  useEffect(() => () => {
    alive.current = false;
  }, []);

  const turns = useRef({});
  async function read(tool, done, failed) {
    const mine = (turns.current[tool] = (turns.current[tool] || 0) + 1);
    const ifLast = (show) => (answer) => alive.current && mine === turns.current[tool] && show(answer);
    await readFrom(link, node, tool).then(ifLast(done), ifLast(failed));
  }
  const readList = () =>
    read('fleet.list', (r) => (setListed(r?.machines || []), setError(null)), setError);
  const discover = () =>
    may('fleet.discover')
      ? read('fleet.discover', (r) => (setFound(r?.candidates || []), setFindError(null)), (err) => (setFound([]), setFindError(err)))
      : setFound([]);
  const load = () => Promise.all([readList(), discover()]);
  useEffect(() => {
    load();
  }, [link, node]);
  useEffect(() => onRegisterRefresh?.(load), [onRegisterRefresh, link, node]);

  // A link from a machine's own screen opens that machine.
  const openItem = item && listed ? listed.find((m) => m.name === item) : null;
  useEffect(() => {
    if (openItem) edit(openItem);
  }, [openItem?.name]);

  async function edit(machine) {
    askFor(machine.name);
    let entry = { found: false, simple: false, keep: {} };
    let unread = null;
    // Why it cannot be changed here, should that be so.
    let why = `This device cannot read how ${shortName(machine.name)} is set up in fleet.toml on ${shortName(node)}.`;
    if (may('config.read')) {
      why = `${shortName(machine.name)} is set up by hand in fleet.toml on ${shortName(node)}.`;
      try {
        const read = await readFrom(link, node, 'config.read', { document: 'fleet.toml' });
        entry = readMachineEntry(read?.content, machine.name);
      } catch (err) {
        unread = err;
      }
    }
    if (!alive.current || asked.current !== machine.name) return;
    askFor(null);
    setForm({ machine, entry, unread, why });
  }

  function openNew(name = '', address = '') {
    askFor(null);
    setForm({ machine: null, entry: null, name, address });
  }

  const changing = useChanges();
  const isChanging = (name) => Boolean(changing(node, `machine ${name}`));
  useReadAgain((machine) => {
    if (machine !== node) return null;
    // A look around the tailnet takes longer, and no machine in the list waits for it.
    discover();
    return readList();
  });
  /** Calls `tool` for a machine. When the answer is lost, `isDone` reads it from the list. */
  const set = (tool, args, isDone) =>
    change(node, `machine ${args.name}`, () =>
      makeSure(
        node,
        () => link.call(tool, args, { on: node }),
        async () => isDone((await readFrom(link, node, 'fleet.list')).machines.find((m) => m.name === args.name)),
      ),
    );

  const join = (args) => set('fleet.add', args, (m) => addressOf(m) === args.ssh && (m.mac || '') === (args.mac || ''));

  // A link straight to one machine is done once its form is gone.
  const LIST = routeHref({ section: 'settings', page: MACHINE_ACTION });
  function closeForm() {
    setForm(null);
    if (item) leaveScreen(LIST);
  }

  function remove(name) {
    onRequestConfirm({
      title: `Remove ${shortName(name)} from the fleet?`,
      doing: `Removing ${shortName(name)} from the fleet`,
      summary: `${shortName(node)} no longer lists it. ${taken.length > 2 ? 'Your other machines do until you share settings. ' : ''}Nothing on ${shortName(name)} is deleted, and it can be added again.`,
      confirmLabel: 'Remove',
      async onConfirm() {
        await set('fleet.remove', { name }, (m) => !m);
        setForm((now) => (now === form ? null : now));
        onRefreshFleet?.();
      },
    });
  }

  const taken = (listed || []).map((m) => m.name);
  const nearby = (found || []).filter((c) => canJoinFleet(c) && !taken.includes(c.name));
  // A name that is taken would be replaced, so nothing is added before the fleet is known.
  const mayAdd = may('fleet.add') && Boolean(listed);

  return html`
    <div class="manage">
      ${error ? html`<${UnreadNotice} error=${error} onRetry=${load} alone=${!listed} />` : null}
      ${found === null
        ? error ? null : html`<${Waiting} rows=${2}>Looking on your tailnet…<//>`
        : nearby.length > 0
          ? html`
              <h2 class="label">On your tailnet</h2>
              <div class="list">
                ${nearby.map(
                  (c) => html`
                    <div key=${c.ssh} class="row">
                      <span class=${c.online && !cutOff ? 'dot' : 'dot off'} aria-hidden="true"></span>
                      <span class="body">
                        <span class="title"><${MachineName} name=${c.name} /></span>
                        <span class="sub">${c.online ? osName(c.os) : `${osName(c.os)}, off`}</span>
                      </span>
                      ${mayAdd
                        ? html`<button type="button" class="btn small" disabled=${isChanging(c.name)} aria-label=${`Add ${c.name}`}
                            onClick=${() => openNew(c.name, c.ssh)}>Add</button>`
                        : null}
                    </div>
                  `,
                )}
              </div>
            `
          : error
            ? null
            : findError && findError.code !== 'unsupported'
              ? html`<${UnreadNotice} error=${findError} title=${`${node} could not look on your tailnet.`} kind="neutral" onRetry=${discover} />`
              : html`<p class="manage-gaps">${findError
                  ? 'Tailscale does not answer here, so machines cannot be found by themselves.'
                  : 'Every machine on your tailnet is already in the fleet.'}</p>`}
      ${!listed && !error && found ? html`<${Waiting} rows=${2}>Reading the fleet…<//>` : null}
      ${mayAdd
        ? html`<div class="manage-actions">
            <button type="button" class=${nearby.length ? 'btn' : 'btn primary'}
              onClick=${() => openNew()}>Add by address</button>
          </div>`
        : null}

      ${listed?.length
        ? html`
            <h2 class="label">In the fleet</h2>
            <div class="list">
              ${listed.map((m) => {
                const body = html`
                  <span class="body">
                    <span class="title"><${MachineName} name=${m.name} /></span>
                    <span class="sub">${joined[m.name] ? joinTitle(m.name, joined[m.name]) : describeEntry(m)}</span>
                  </span>
                `;
                return mayAdd || may('fleet.remove')
                  ? html`<button key=${m.name} type="button" class=${isChanging(m.name) || opening === m.name ? 'row off' : 'row'} aria-busy=${opening === m.name ? 'true' : undefined} disabled=${isChanging(m.name)} onClick=${() => (joined[m.name] ? setJoining(m.name) : edit(m))}>${body}</button>`
                  : html`<div key=${m.name} class="row">${body}</div>`;
              })}
            </div>
          `
        : null}

      ${form
        ? html`<${MachineForm} key=${form.machine?.name || form.address} form=${form} taken=${taken} mayAdd=${mayAdd}
            locked=${Boolean(form.machine) && isChanging(form.machine.name)}
            onRemove=${form.machine && form.machine.name !== item && may('fleet.remove') ? () => remove(form.machine.name) : null}
            onClose=${closeForm} onSave=${join}
            onDone=${(name) => {
              setForm(null);
              if (!isJoining(joined[name])) joins.patch(HERE, { [name]: undefined });
              setJoining(name);
            }} />`
        : null}
      ${joining
        ? html`<${JoinSheet} key=${joining} name=${joining} state=${joined[joining]} link=${link} node=${node} mayInstall=${may('fleet.install')} maySync=${may('fleet.sync')}
            onClose=${() => {
              setJoining(null);
              if (item) leaveScreen(LIST);
              onRefreshFleet?.();
            }} />`
        : null}
    </div>
  `;
}

const osName = (os) => ({ linux: 'Linux', macos: 'macOS', windows: 'Windows' })[os] || os || 'Unknown system';

function describeEntry(m) {
  if (m.this_node) return 'This machine';
  if (m.via) return `Through ${shortName(m.via)}`;
  const targets = (m.systems || []).map((s) => (Array.isArray(s.target) ? s.target.join(' ') : s.target));
  return shortName(targets.filter(Boolean).join(', '), LONG_LINE);
}

/** The one address of a machine that is reached over SSH, or ''. */
function addressOf(machine) {
  const first = machine?.systems?.[0]?.target;
  return typeof first === 'string' ? first : '';
}

function MachineForm({ form, taken, mayAdd, locked, onRemove, onClose, onSave, onDone }) {
  const { machine, entry } = form;
  const wasAddress = machine ? addressOf(machine) : form.address;
  const [address, setAddress] = useState(wasAddress || '');
  const [name, setName] = useState(machine?.name || form.name || '');
  const [named, setNamed] = useState(Boolean(machine || form.name));
  const [mac, setMac] = useState(machine?.mac || '');
  const [tried, setTried] = useState(false);

  if (machine && (!mayAdd || !entry.simple || !wasAddress)) {
    return html`
      <${Sheet} title=${shortName(machine.name)} onClose=${onClose} className="manage-sheet">
        <p>${describeEntry(machine)}</p>
        ${form.unread
          ? html`<${Notice} error=${form.unread} />`
          : mayAdd
            ? html`<p>${form.why} ${onRemove ? 'Change it there.' : 'Add its wake address there.'}</p>`
            : null}
        <div class="actions">
          <button type="button" class="btn" onClick=${onClose}>Close</button>
          ${onRemove ? html`<button type="button" class="btn danger" disabled=${locked} onClick=${onRemove}>Remove</button>` : null}
        </div>
      <//>
    `;
  }

  const problems = machineProblems({ name, address, mac }, machine ? [] : taken);
  const show = tried ? problems : {};
  async function save() {
    setTried(true);
    if (Object.keys(problems).length) return false;
    const args = { ...(entry?.keep || {}), name, ssh: address.trim() };
    if (mac.trim()) args.mac = mac.trim().replace(/-/g, ':').toLowerCase();
    if (machine?.wake_via?.length) args.wake_via = machine.wake_via;
    return onSave(args);
  }
  return html`
    <${FormSheet} title=${machine ? shortName(machine.name) : 'Add a machine'} doing=${`${machine ? 'Saving' : 'Adding'} ${shortName(name)}`} submit=${machine ? 'Save' : 'Add'}
      onSubmit=${save} onClose=${onClose} onDone=${() => onDone(name)} locked=${locked}>
      <${TextField} label="Address" value=${address} placeholder="me@studio.example" inputmode="url" problem=${show.address}
        onInput=${(v) => {
          setAddress(v);
          if (!named) setName(nameFromAddress(v));
        }} />
      ${machine
        ? null
        : html`<${TextField} label="Name" value=${name} problem=${show.name}
            onInput=${(v) => {
              setNamed(v !== '');
              setName(toMachineName(v));
            }} />`}
      <${TextField} label="Wake address" value=${mac} placeholder="02:00:00:00:00:01" problem=${show.mac}
        hint="The network card’s MAC address. Only needed to switch it on from here." onInput=${setMac} />
      ${onRemove ? html`<button type="button" class="btn quiet manage-remove" onClick=${onRemove}>Remove from the fleet</button>` : null}
    <//>
  `;
}

/**
 * How far each new machine got since it was added: `{ phase, version, note, problems, error, tried, unasked }`
 * by name. It goes on when its sheet is closed.
 */
const joins = keepState();
const HERE = 'joins';
/** The machine whose sheet is open. */
let openJoin = null;
const isJoining = (state) => state?.phase === 'ping' || state?.phase === 'install';

function joinTitle(machine, { phase, tried, unasked, error }) {
  const name = shortName(machine);
  if (phase === 'ping') return `Reaching ${name}…`;
  if (phase === 'install') return `Installing Legion on ${name}…`;
  if (phase === 'ready') return `${name} is ready`;
  // What this device's machine did not do or say is no word about the new one.
  if (unasked || error?.unsure) return `${name} is added`;
  return tried ? `Legion was not installed on ${name}` : `${name} is added but does not answer`;
}

function putJoin(name, state) {
  joins.patch(HERE, { [name]: state });
  if (!state || isJoining(state) || openJoin === name) return;
  say(`${joinTitle(name, state)}.`, state.error);
}

const probe = async (link, node, name) =>
  (await readFrom(link, node, 'fleet.ping', { machines: [name], timeout_s: 15 }))?.results?.[0];

async function pingNew(link, node, name) {
  putJoin(name, { phase: 'ping' });
  try {
    const answer = await probe(link, node, name);
    putJoin(name, answer?.reachable ? { phase: 'ready', version: answer.version } : { phase: 'silent', error: answer?.error });
  } catch (error) {
    putJoin(name, { phase: 'silent', error, unasked: true });
  }
}

async function installOn(link, node, name) {
  putJoin(name, { phase: 'install' });
  try {
    const result = await makeSure(node, () => link.call('fleet.install', { machine: name }, { on: node }), async () => {
      const answer = await probe(link, node, name);
      return answer?.reachable && { installed_version: answer.version };
    }, LONG_MS);
    putJoin(name, { phase: 'ready', version: result?.installed_version, note: result?.note, problems: result?.problems });
  } catch (error) {
    putJoin(name, { phase: 'silent', error, tried: true });
  }
}

// After a machine is added: does it answer, is Legion on it, and what is left to do.
function JoinSheet({ name, state = { phase: 'ping' }, link, node, mayInstall, maySync, onClose }) {
  const ping = () => pingNew(link, node, name);
  useLayoutEffect(() => {
    openJoin = name;
    if (!joins.get(HERE)[name]) ping();
    return () => {
      openJoin = null;
      if (!isJoining(joins.get(HERE)[name])) joins.patch(HERE, { [name]: undefined });
    };
  }, []);

  const busy = isJoining(state);
  return html`
    <${Sheet} title=${joinTitle(name, state)} onClose=${onClose} className="manage-sheet">
      <div class="manage-join" role="status">
        ${busy ? html`<p>${state.phase === 'install' ? 'This can take a minute.' : 'Up to 15 seconds.'}</p>` : null}
        ${state.phase === 'ready' ? html`<p>It runs Legion ${state.version}.${maySync ? ' Share your settings so the other machines know it too.' : ''}</p>` : null}
        ${state.note ? html`<p>${state.note}</p>` : null}
        ${(state.problems || []).map((p, i) => html`<${Notice} key=${i} error=${p} kind="neutral" />`)}
        ${state.phase === 'silent'
          ? html`
              ${state.error ? html`<${Notice} error=${state.unasked ? state.error : { ...state.error, machine: null }} technical=${!state.unasked} />` : null}
              ${state.tried || !mayInstall ? null : html`<p>If Legion is not on it yet, it can be installed over SSH.</p>`}
            `
          : null}
      </div>
      <div class="actions">
        <button type="button" class="btn" onClick=${onClose}>${busy ? 'Continue in the background' : 'Done'}</button>
        ${state.phase === 'silent' ? html`<button type="button" class="btn" onClick=${ping}>Try again</button>` : null}
        ${state.phase === 'silent' && mayInstall
          ? html`<button type="button" class="btn primary" onClick=${() => installOn(link, node, name)}>Install Legion</button>`
          : null}
        ${state.phase === 'ready' && maySync
          ? html`<a class="btn primary" href=${routeHref({ section: 'actions', action: 'sync' })}>Share settings</a>`
          : null}
      </div>
    <//>
  `;
}
