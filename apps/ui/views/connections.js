// Settings > Connections: the machines this device can use, and the devices that can use the
// machine it is on. Both are plain lists of names with one fact each; everything else about a
// machine, a device or an invite is on its own page.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { CodeText, CutOff, Loading, Notice, PassingNote, SwipeRow, UnreadNotice, useCutOff } from './common.js';
import { FileNameSingle } from './file-name.js';
import {
  Facts,
  findTool,
  Lines,
  LIST_HREF,
  Outcome,
  OwnerSwitch,
  RoleChoice,
  subHref,
  ValueRow,
} from './connection-parts.js';
import { InvitePage } from './invite.js';
import { change, say, sayLate, useChanges, useLastSaid, useReadAgain } from './kept.js';
import { PairFlow, usePairing } from './pair-flow.js';
import { PairingAccess } from './start.js';
import { describePlan, joinNames, makeSure, planRow, readCopies, readFrom, summarizeSync, syncArgs } from '../lib/manage.js';
import { describePlainPermissions } from '../lib/activity.js';
import { formatRelativeTime, shortName } from '../lib/format.js';
import { goUp } from '../lib/history.js';
import { describeRoleAccess } from '../lib/schema.js';
import {
  buildDeviceRemoveArgs,
  buildDeviceSetArgs,
  buildRelayedConnections,
  describeConnectionRoute,
  describeIncomingDevice,
  extractInviteRoles,
  findIncomingDevice,
  formatDeviceRemovedNotice,
  formatDisagreementNotice,
  formatLearnRejectionTechnical,
  formatPairSyncNotice,
  inviteTimeLeft,
  isOwnDevice,
  isReservedNameConnection,
  missedByFleet,
  normalizeNodeRoles,
  parsePolicyForInvite,
  recordedDeviceRole,
  RESERVED_NAME_HINT,
  shortAccess,
} from '../lib/settings.js';

/** The roles `node` has, as its own words: from the node, else read from its policy. */
function useNodeRoles({ link, node, tools, allowedSet, enabled }) {
  const [roles, setRoles] = useState([]);
  const [rolesFailed, setRolesFailed] = useState(null);
  const [attempt, setAttempt] = useState(0);
  const hasTool = Boolean(findTool(tools, 'device.roles'));
  const canReadPolicy = Boolean(findTool(tools, 'config.read', allowedSet));

  useEffect(() => {
    setRoles([]);
    setRolesFailed(null);
  }, [node]);

  useEffect(() => {
    if (!enabled || !node) return undefined;
    let alive = true;
    const settle = (found, error = null) => {
      setRoles(found);
      setRolesFailed(error);
    };
    (async () => {
      if (hasTool) {
        try {
          const found = normalizeNodeRoles(await readFrom(link, node, 'device.roles'));
          if (alive && found) {
            settle(found);
            return;
          }
        } catch (error) {
          if (alive && !canReadPolicy) settle([], error);
          // Otherwise read the policy instead.
        }
      }
      if (!canReadPolicy) return;
      try {
        const res = await readFrom(link, node, 'config.read', { document: 'policy.toml' });
        if (!alive || !res?.exists || typeof res.content !== 'string') return;
        settle(
          extractInviteRoles(parsePolicyForInvite(res.content), null, {
            allowOwner: true,
            tools,
            technical: false,
          }),
        );
      } catch (error) {
        if (alive) settle([], error);
      }
    })();
    return () => {
      alive = false;
    };
  }, [link, node, enabled, hasTool, canReadPolicy, tools, attempt]);

  return { roles, rolesFailed, readRoles: () => setAttempt((n) => n + 1) };
}

// ── Pair a machine ───────────────────────────────────────────────────────────────────────────

function PairMachinePage({ link, linkState, pairingController, pairingState, onConnected }) {
  const { ctrl, state } = usePairing({
    link,
    pairingController,
    pairingState,
    home: LIST_HREF,
    onConnected,
  });
  return html`
    <${PairFlow}
      link=${link}
      linkState=${linkState}
      ctrl=${ctrl}
      state=${state}
      screen="settings"
      footer=${html`<${PairingAccess} />`}
    />
  `;
}

// ── One machine ──────────────────────────────────────────────────────────────────────────────

function sameList(a, b) {
  const la = Array.isArray(a) ? a : [];
  const lb = Array.isArray(b) ? b : [];
  return la.length === lb.length && la.every((v, i) => v === lb[i]);
}

/** What a machine was known by, beside what another machine now reports about it. */
function identityRows(change) {
  const pairs = [
    ['Fingerprint', change.old_fingerprints, change.new_fingerprints, true],
    ['Address', change.old_hosts, change.hosts, false],
    ['Port', [change.old_port], [change.port], false],
    ['Account', [change.old_user], [change.user], false],
  ];
  const rows = [];
  for (const [what, before, after, always] of pairs) {
    const was = (before || []).filter(Boolean).map(String);
    const now = (after || []).filter(Boolean).map(String);
    if (!always && (was.length === 0 || now.length === 0 || sameList(was, now))) continue;
    rows.push([
      what,
      html`
        <span class="fact-line"><span class="fact-when">Was</span>${was.join(', ') || 'not known'}</span>
        <span class="fact-line"><span class="fact-when">Now</span>${now.join(', ') || 'not reported'}</span>
      `,
      { mono: true },
    ]);
  }
  return rows;
}

function asOf(entry) {
  if (!entry || (entry.reachable !== false && !entry.whoamiStale && !entry.whoami?.stale)) return '';
  const at = entry.roleCheckedAt || entry.role_checked_at;
  return at ? `, as of ${formatRelativeTime(at)}` : ', last known';
}

/** What this device may do there. Names of tools say nothing until the list of tools is there. */
function accessValue(whoami, tools, entry) {
  return tools.length > 0 || !whoami?.tools ? `${describePlainPermissions(whoami, tools)}${asOf(entry)}` : null;
}

function MachinePage({
  entry,
  isFirst,
  reach,
  disagreement,
  link,
  capsStore = null,
  tools,
  canSyncFrom,
  technical,
  busy,
  onSelect,
  onAccept,
  onDismiss,
  onForget,
  onSync,
}) {
  const [live, setLive] = useState({ whoami: null, tools: null, unread: false });
  const name = entry?.node;
  const ownWhoami = entry && entry.whoami?.node === name ? entry.whoami : null;

  useEffect(() => {
    setLive({ whoami: null, tools: null, unread: false });
    if (!name || ownWhoami) return undefined;
    let alive = true;
    readFrom(link, name, 'meta.whoami')
      .then((res) => {
        if (alive && res) setLive((prev) => ({ ...prev, whoami: res }));
      })
      .catch(() => {
        if (alive) setLive((prev) => ({ ...prev, unread: true }));
      });
    const list = capsStore
      ? capsStore.ensure(name).then((e) => e?.tools)
      : typeof link.tools === 'function'
        ? link.tools({ on: name })
        : Promise.resolve(null);
    list
      .then((found) => {
        if (alive && Array.isArray(found)) setLive((prev) => ({ ...prev, tools: found }));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [link, capsStore, name, Boolean(ownWhoami)]);

  if (!entry) return html`<div class="empty">This machine is no longer in your connections.</div>`;

  const whoami = ownWhoami || live.whoami;
  const knownTools = live.tools || tools;
  const route = describeConnectionRoute(entry, technical);
  const change = entry.identity_changed || null;
  const isPaired = Boolean(change && (change.is_paired || entry.origin === 'paired'));
  const conflicts = Array.isArray(change?.conflicts) ? change.conflicts : [];
  const reserved = isReservedNameConnection(entry);
  const introducer = entry.learned_from || entry.route_via;
  const canForget = !entry.relayedOnly && entry.via !== 'local';

  const forgetButton = canForget
    ? html`
        <button type="button" class="btn remove" disabled=${Boolean(busy)} onClick=${() => onForget(name)}>
          Forget connection
        </button>
      `
    : null;

  return html`
    <div class="settings-page">
      ${reserved
        ? html`
            <div class="notice" role="status">
              <strong>This machine uses the name kept for this computer</strong>
              <span>${RESERVED_NAME_HINT}</span>
            </div>
          `
        : null}

      ${change
        ? html`
            <section class="identity-change" aria-label="Identity changed">
              <div class="notice" role="status">
                <strong>Identity changed</strong>
                <span>${route.hint}</span>
              </div>
              <${Facts} rows=${identityRows(change)} />
              ${conflicts.length > 0
                ? html`
                    <h2 class="label">Conflicting reports</h2>
                    <${Facts}
                      rows=${conflicts.map((c) => [
                        c.reported_by,
                        `${(c.fingerprints || []).join(', ') || 'No fingerprint'}${
                          c.hosts?.length ? ` at ${c.hosts.join(', ')}:${c.port}` : ''
                        }`,
                        { mono: true },
                      ])}
                    />
                  `
                : null}
              <div class="page-actions">
                ${!isPaired && conflicts.length === 0 && onAccept
                  ? html`
                      <button
                        type="button"
                        class="btn primary"
                        disabled=${Boolean(busy)}
                        aria-busy=${busy === 'accept' ? 'true' : undefined}
                        onClick=${() => onAccept(name, change.new_fingerprints || [])}
                      >
                        Accept new identity
                      </button>
                    `
                  : null}
                ${isPaired && link.kind === 'app'
                  ? html`<a class="btn primary" href=${subHref('pair')}>Pair again</a>`
                  : null}
                ${onDismiss
                  ? html`
                      <button type="button" class="btn" disabled=${Boolean(busy)} aria-busy=${busy === 'dismiss' ? 'true' : undefined} onClick=${() => onDismiss(name)}>
                        Dismiss
                      </button>
                    `
                  : null}
              </div>
            </section>
          `
        : null}

      ${!change && route.kind === 'not_synced'
        ? html`
            <div class="notice neutral" role="status">
              <strong>${name} does not know this device yet</strong>
              <span>
                ${technical
                  ? html`<${CodeText} text=${route.hint} />`
                  : canSyncFrom(introducer)
                    ? `${introducer} has to share its device list with it.`
                    : `Ask the owner of ${introducer} to sync the machines.`}
              </span>
              ${canSyncFrom(introducer)
                ? html`
                    <div class="actions">
                      <button
                        type="button"
                        class="btn primary small"
                        disabled=${Boolean(busy)}
                        aria-busy=${busy === 'sync' ? 'true' : undefined}
                        onClick=${() => onSync(introducer, name)}
                      >
                        Share device list
                      </button>
                    </div>
                  `
                : null}
            </div>
          `
        : null}

      ${disagreement
        ? html`
            <div class="notice" role="status">
              <strong>${disagreement.title}</strong>
              ${disagreement.details.length > 0
                ? disagreement.details.map((line) => html`<span class="mono" key=${line}>${line}</span>`)
                : html`<span>Pair with ${name} itself to settle it.</span>`}
            </div>
          `
        : null}

      <${Facts}
        rows=${[
          ['Status', reach === 'asking' ? null : REACH_WORD[reach]],
          ['Access', whoami ? accessValue(whoami, knownTools, entry) : live.unread && reach === 'on' ? 'Could not be read' : null],
          ['Connection', change ? null : isFirst && route.kind !== 'relay' ? `${route.short}, used first` : route.short],
          ['Learned from', nameValue(entry.learned_from)],
          ['Signed in as', nameValue(whoami?.principal || entry.principal)],
          technical && ['Role', whoami?.role || entry.role],
          technical && ['Via', entry.via],
          technical && ['Origin', entry.origin],
          technical && ['Path', entry.path, { mono: true }],
          technical &&
            whoami &&
            knownTools.length > 0 && [
              'Allows',
              describeRoleAccess(whoami, knownTools).map(
                (line) => html`<span class="fact-line" key=${line}>${line}</span>`,
              ),
            ],
          technical && ['Direct route', formatLearnRejectionTechnical(entry.learn_rejection)],
        ]}
      />

      ${route.kind === 'relay' && link.kind === 'app'
        ? html`<p class="hint">Works only while ${introducer} is on. Pair with it to reach it directly.</p>`
        : null}

      <div class="page-actions">
        ${!isFirst && !entry.relayedOnly && onSelect && !change && !reserved
          ? html`
              <button type="button" class="btn" disabled=${Boolean(busy)} aria-busy=${busy === 'select' ? 'true' : undefined} onClick=${() => onSelect(name)}>
                Use this machine first
              </button>
            `
          : null}
        ${forgetButton}
      </div>
    </div>
  `;
}

// ── A device that may use this machine ───────────────────────────────────────────────────────

const NO_ACCESS = {
  name: 'nobody',
  description: 'no access (it stays paired, but can do nothing)',
  ownerStrength: false,
};

function DevicePage({
  device,
  missing,
  node,
  others,
  tools,
  allowedSet,
  whoami,
  roles,
  rolesFailed,
  readRoles,
  roleDescriptions,
  technical,
  link,
  onRequestConfirm,
  onRead,
  onRemoved,
}) {
  const [name, setName] = useState(device?.name || '');
  const [role, setRole] = useState(device?.role || '');
  const [allowOwner, setAllowOwner] = useState(false);
  const id = `device ${device?.id || device?.name}`;
  /** What is being done to this device: `save`, `confirm` or `remove`. */
  const busy = useChanges()(node, id);
  const [error, setError] = useState(null);
  const [missed, setMissed] = useState('');
  const shown = useRef(true);
  useEffect(() => () => {
    shown.current = false;
  }, []);

  // A device that waits for approval is listed without the access it gets. That is on file, or as
  // listed when it shares its name with something else. `undefined` until read, '' when it cannot be.
  const waits = Boolean(device?.quarantined);
  const [onFile, setOnFile] = useState(undefined);
  useEffect(() => {
    if (!waits) return undefined;
    let live = true;
    readFrom(link, node, 'config.read', { document: 'devices.toml' }).then(
      (read) => live && setOnFile(recordedDeviceRole(read?.content, device.id) || device.role),
      () => live && setOnFile(''),
    );
    return () => {
      live = false;
    };
  }, [link, node, waits, device?.id]);

  // Before the page is painted, or it would wipe what someone quick has typed already.
  useLayoutEffect(() => {
    setName(device?.name || '');
    setRole(device?.role || '');
    setAllowOwner(false);
  }, [device?.id, device?.name, device?.role]);

  if (!device) {
    return missing;
  }

  const state = describeIncomingDevice(device, { roleDescriptions, node });
  const own = isOwnDevice(device, whoami);
  const canSet =
    Boolean(findTool(tools, 'device.set', allowedSet)) && !device.foreign && !device.local_only;
  // Only a role that belongs to this device alone can be changed from here.
  const mayChoose =
    canSet && (whoami?.role || 'owner') === 'owner' && String(device.principal || '').startsWith('device:');
  const canSetRole = mayChoose && roles.length > 0;
  const canRemove = Boolean(findTool(tools, 'device.remove', allowedSet));
  const options = canSetRole ? [...roles, NO_ACCESS] : [];
  const chosen = options.find((o) => o.name === role) || null;
  const ownerStrength = Boolean(chosen?.ownerStrength && role !== device.role);
  const wanted = buildDeviceSetArgs(device, { name, role, ownerStrength, allowOwner });

  const isStrong = (name) => name === 'owner' || Boolean(roles.find((r) => r.name === name)?.ownerStrength);
  const maybeStrong = isStrong(onFile) || ![NO_ACCESS, ...roles].some((r) => r.name === onFile);
  /** The device as it is on file now, if it still is. */
  const lookUp = async () => {
    const { devices = [] } = await readFrom(link, node, 'device.list');
    return devices.find((d) => (device.id ? d.id === device.id : d.fingerprint === device.fingerprint));
  };
  async function run(what, args) {
    setError(null);
    setMissed('');
    const send = () =>
      makeSure(node, () => link.call('device.set', args, { on: node }), async () => {
        const now = await lookUp();
        const isDone =
          now && (!args.role || now.role === args.role) && (!args.rename || now.name !== device.name) && (!args.confirm || !now.quarantined);
        return isDone && { ...now, unsaid: true };
      });
    try {
      const result = await change(node, id, send, what);
      const names = !args.role ? [] : result.unsaid ? others.map((m) => m.name) : missedByFleet(result);
      const text = names.length ? `${joinNames(names)} ${result.unsaid ? 'may not have got this' : 'did not get this yet'}` : '';
      if (shown.current) setMissed(text);
      else if (text) say(`${result.name} was changed on ${node}. ${text}.`);
      // One without an id is found by its name, which is another now.
      if (args.rename && !device.id && shown.current) {
        await onRead();
        if (shown.current) window.location.replace(subHref('incoming', result.name));
      }
    } catch (err) {
      if (shown.current) setError(err);
      else sayLate(`Changing ${device.name}`, err);
    }
  }

  function askRemove() {
    const alone = device.local_only || device.foreign || device.unconfirmed;
    const now = device.unconfirmed
      ? 'It never finished pairing.'
      : `It loses access to ${alone ? node : 'your machines'}.`;
    const off = alone ? [] : others.filter((m) => !m.reachable && !m.asking).map((m) => m.name);
    const more = [
      off.length ? `${joinNames(off)} ${off.length === 1 ? 'is' : 'are'} off and will let it in until settings are shared.` : '',
      isStrong(device.role) ? 'Devices it let in keep their access.' : '',
      own ? 'You would have to pair it again.' : '',
    ];
    onRequestConfirm({
      title: `Remove ${shortName(device.name)}?`,
      doing: `Removing ${shortName(device.name)}`,
      summary: [own ? 'That is this device.' : '', now, ...more].filter(Boolean).join(' '),
      confirmLabel: 'Remove',
      danger: true,
      async onConfirm() {
        const send = () =>
          makeSure(
            node,
            () => link.call('device.remove', buildDeviceRemoveArgs(device), { on: node }),
            async () => !(await lookUp()) && { unsaid: true },
          );
        const res = await change(node, id, send, 'remove');
        const unsaid = res?.unsaid && !alone && others.length > 0;
        return onRemoved(
          unsaid
            ? `${device.name} was removed here, but ${joinNames(others.map((m) => m.name))} may still let it in until settings are shared.`
            : formatDeviceRemovedNotice(device, res),
        );
      },
    });
  }

  return html`
    <div class="settings-page">
      <${Outcome} of=${error}><${Notice} error=${error} /><//>
      <${Outcome} of=${missed}>
        <${Notice} title=${missed} hint="There it has its old access until settings are shared." kind="" />
      <//>
      ${state.explain
        ? html`
            <div class=${state.warn ? 'notice' : 'notice neutral'} role="status">
              <strong>${state.value}</strong>
              <span>${state.explain}${state.kind === 'conflict' && canSetRole ? ' Choose which it gets.' : ''}</span>
              ${technical && device.status ? html`<span class="mono">${device.status}</span>` : null}
              ${state.kind === 'approve' && canSet
                ? html`
                    ${onFile !== undefined && maybeStrong ? html`<${OwnerSwitch} checked=${allowOwner} disabled=${Boolean(busy)} onChange=${setAllowOwner} />` : null}
                    <div class="actions">
                      <button
                        type="button"
                        class="btn primary small"
                        disabled=${Boolean(busy) || onFile === undefined || (maybeStrong && !allowOwner)}
                        aria-busy=${busy === 'confirm' ? 'true' : undefined}
                        onClick=${() => run('confirm', { ...buildDeviceRemoveArgs(device), confirm: true })}
                      >
                        Allow
                      </button>
                    </div>
                  `
                : null}
            </div>
          `
        : null}

      ${canSet
        ? html`
            <form
              id="device-form"
              onSubmit=${(e) => {
                e.preventDefault();
                if (wanted) run('save', wanted);
              }}
            >
              <label class="field">
                <span>Name</span>
                <input
                  type="text"
                  value=${name}
                  autocomplete="off"
                  disabled=${Boolean(busy)}
                  onInput=${(e) => setName(e.target.value)}
                />
              </label>
              ${canSetRole && state.kind !== 'approve'
                ? html`
                    <h2 class="label">${others.length > 0 ? 'Access to all your machines' : 'Access'}</h2>
                    <${RoleChoice}
                      options=${options}
                      value=${role}
                      disabled=${Boolean(busy)}
                      showNames=${technical}
                      onChange=${(next) => {
                        setRole(next);
                        setAllowOwner(false);
                      }}
                    />
                    ${ownerStrength
                      ? html`<${OwnerSwitch} checked=${allowOwner} disabled=${Boolean(busy)} onChange=${setAllowOwner} />`
                      : null}
                  `
                : null}
            </form>
          `
        : null}

      ${rolesFailed && mayChoose && state.kind !== 'approve'
        ? html`<${UnreadNotice} error=${rolesFailed} title=${`${node} did not say which roles it has.`} hint=${null} onRetry=${readRoles} />`
        : null}

      <${Facts}
        rows=${[
          !canSet && ['Name', device.name],
          waits
            ? ['Access once allowed', onFile === '' ? 'Could not be read' : onFile && shortAccess(onFile, roleDescriptions)]
            : !canSetRole && ['Access', describeIncomingDevice({ role: device.role }, { roleDescriptions, node }).value],
          ['Paired', device.added ? formatRelativeTime(device.added) : null],
          ['Paired on', device.paired_on && device.paired_on !== node ? device.paired_on : null],
          own && ['This device', 'You are using it now'],
          technical && ['Role', device.role],
          technical && ['Principal', device.principal],
          technical && ['Id', device.id, { mono: true }],
          technical && ['Fingerprint', device.fingerprint, { mono: true }],
          technical && ['Legion home', device.home, { mono: true }],
        ]}
      />

      <div class="page-actions">
        ${wanted
          ? html`
              <button
                type="submit"
                form="device-form"
                class="btn primary"
                disabled=${Boolean(busy) || (ownerStrength && !allowOwner)}
                aria-busy=${busy === 'save' ? 'true' : undefined}
              >
                Save
              </button>
            `
          : null}
        ${canRemove
          ? html`
              <button type="button" class="btn remove" disabled=${Boolean(busy)} onClick=${askRemove}>
                Remove
              </button>
            `
          : null}
      </div>
    </div>
  `;
}

// ── The list ─────────────────────────────────────────────────────────────────────────────────

/** Whether a machine answers, from the last look at the fleet: 'on', 'off', 'asking' or 'silent'. */
function machineReach(entry, snapshot, nodeInfo) {
  const seen = (snapshot?.machines || []).find(
    (m) => m?.name === entry.node || (entry.via === 'local' && m?.this_node),
  );
  if (seen?.unanswered) return 'silent';
  if (!seen && nodeInfo?.node === entry.node && typeof nodeInfo.reachable === 'boolean') {
    return nodeInfo.reachable ? 'on' : 'off';
  }
  if (!seen || seen.asking || seen.status === 'asking') return 'asking';
  return seen.reachable ? 'on' : 'off';
}

/** A name as a value on a page of its own. */
const nameValue = (name) => name && html`<${FileNameSingle} name=${name} lines=${3} />`;

const REACH_WORD = { on: 'On', off: 'Off', asking: 'Checking', silent: 'Not reachable' };

function MachineRow({ entry, first, reach, disagreement, technical, busy, onForget }) {
  const route = describeConnectionRoute(entry, technical);
  const reserved = isReservedNameConnection(entry);
  let value = route.short;
  let warn = false;
  if (reserved) {
    value = 'Name not allowed';
    warn = true;
  } else if (route.isIdentityChanged) {
    warn = true;
  } else if (disagreement) {
    value = 'Reports differ';
    warn = true;
  } else if (first && reach === 'off') {
    value = 'Not reachable';
    warn = true;
  } else if (first) {
    value = 'Used first';
  }
  const row = html`
    <${ValueRow}
      href=${subHref('node', entry.node)}
      title=${html`<bdi>${entry.node}</bdi>`}
      value=${technical && !warn ? `${value}, ${entry.role || 'unknown role'}` : value}
      warn=${warn}
      lead=${html`
        <span
          class=${reach === 'on' ? 'dot' : reach === 'asking' ? 'dot asking' : 'dot off'}
          role="img"
          aria-label=${REACH_WORD[reach]}
        ></span>
      `}
    />
  `;
  if (entry.relayedOnly || entry.via === 'local') return row;
  return html`
    <${SwipeRow} actionLabel="Forget" disabled=${busy} onAction=${() => onForget(entry.node)}>
      ${row}
    <//>
  `;
}

/** Back to the list. The page of something that is gone is not left behind in the history. */
/** What each machine last said of the devices that can use it. */
const lastDevices = new Map();
const goToList = () => goUp(LIST_HREF);

function inviteName(invite) {
  return invite?.name || String(invite?.principal || '').replace(/^device:/, '') || 'a device';
}

export function ConnectionsPage({
  route,
  deviceNoun,
  link,
  capsStore = null,
  onRegisterRefresh = null,
  linkState,
  pairingController = null,
  pairingState = null,
  nodeInfo,
  tools,
  allowedSet,
  snapshot,
  technical,
  pairNotice,
  onDismissPairNotice,
  onRequestConfirm,
  onSelectNode,
  onAcceptIdentityChange,
  onDismissIdentityChange,
  onDisconnected,
  onConnected,
}) {
  /** What is being done, by the page it was pressed on. */
  const [working, setWorking] = useState({});
  const [error, setError] = useState(null);
  const [notice, setNotice] = useState(null);
  /** Whether that is an answer of now, and not what was known from before. */
  const [isHeard, setHeard] = useState(false);
  const [listError, setListError] = useState(null);
  const changing = useChanges();

  const isApp = link.kind === 'app';
  const node = nodeInfo?.node || linkState?.nodes?.[0]?.node || '';
  const [incoming, setIncoming] = useLastSaid(lastDevices, node, null);
  const others = (snapshot?.machines || []).filter((m) => m.name !== node);
  const cutOff = useCutOff();
  const canInvite = Boolean(findTool(tools, 'device.invite', allowedSet));
  const canAdd = Boolean(findTool(tools, 'fleet.add', allowedSet));
  const canList = Boolean(findTool(tools, 'device.list', allowedSet));
  const canRemove = Boolean(findTool(tools, 'device.remove', allowedSet));
  const canSync = Boolean(findTool(tools, 'fleet.sync', allowedSet));
  const { roles, rolesFailed, readRoles } = useNodeRoles({ link, node, tools, allowedSet, enabled: canList });
  const roleDescriptions = useMemo(
    () => Object.fromEntries(roles.filter((r) => r.description).map((r) => [r.name, r.description])),
    [roles],
  );

  // Moves with the machine and with every page, so what ends late is not said about another one.
  const nodeRef = useRef(node);
  nodeRef.current = node;
  const here = `${route.sub || ''}/${route.item || ''}`;
  const hereRef = useRef(here);
  hereRef.current = here;
  const busy = working[here] || null;
  useEffect(() => () => {
    hereRef.current = null;
  }, []);

  const turn = useRef(0);
  async function loadIncoming() {
    if (!canList || !node) return;
    const mine = ++turn.current;
    const isLast = () => mine === turn.current && nodeRef.current === node;
    try {
      const list = await readFrom(link, node, 'device.list');
      if (!isLast()) return;
      setIncoming(list);
      setHeard(true);
      setListError(null);
    } catch (err) {
      // What was known stays, with a word that it is not fresh.
      if (isLast()) setListError(err);
    }
  }
  useReadAgain((machine) => (machine === node ? loadIncoming() : null));

  const listFailed =
    listError && html`<${UnreadNotice} error=${listError} title=${`${node} did not list its devices.`} hint=${null} kind="neutral" onRetry=${loadIncoming} />`;

  useEffect(() => {
    setHeard(false);
    setListError(null);
  }, [node]);

  useEffect(() => {
    loadIncoming();
  }, [canList, node, route.sub]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function' || route.sub) return undefined;
    return onRegisterRefresh(() => loadIncoming());
  }, [onRegisterRefresh, route.sub, canList, node]);

  // A reason belongs to the page it was said on. What was done is said on the list.
  useEffect(() => {
    setError(null);
    if (route.sub) setNotice(null);
  }, [here]);

  /** Reads the connections again after a change, which a failure here does not undo. */
  const readAgain = () =>
    onDisconnected().catch((err) => say('Your connections could not be read again.', err));

  /** `doing` names it for when its page is gone by then. */
  async function attempt(doing, work, kind = 'forget') {
    setWorking((now) => ({ ...now, [here]: kind }));
    setError(null);
    setNotice(null);
    try {
      await work();
    } catch (err) {
      if (hereRef.current === here) setError(err);
      else sayLate(doing, err);
    } finally {
      setWorking((now) => ({ ...now, [here]: null }));
    }
  }

  function forget(name) {
    onRequestConfirm({
      title: isApp ? `Forget ${shortName(name)}?` : `Forget this ${deviceNoun}?`,
      doing: `Forgetting ${shortName(name)}`,
      summary: isApp
        ? `This ${deviceNoun} loses its connection to ${shortName(name)} until you pair it again.`
        : `This ${deviceNoun} will need a token again to connect.`,
      confirmLabel: isApp ? 'Forget connection' : `Forget this ${deviceNoun}`,
      danger: isApp,
      async onConfirm() {
        let forgotten = false;
        await attempt(`Forgetting ${name}`, async () => {
          if (isApp && typeof link.unpair === 'function') {
            const res = await link.unpair(name);
            if (res?.message) setNotice(res.message);
          } else if (typeof link.forget === 'function') {
            await link.forget();
          }
          forgotten = true;
          await readAgain();
        });
        return forgotten && route.item ? goToList : null;
      },
    });
  }

  /** Looks first, as sending the list can also give the other machine another name. */
  function shareDeviceList(from, to) {
    const doing = `Sharing the device list with ${shortName(to)}`;
    const look = async () => summarizeSync(await readFrom(link, from, 'fleet.sync', { direction: 'status', machines: [to] }));
    return attempt(doing, async () => {
      const sum = await look();
      if (sum.unreachable.includes(to)) throw { code: 'unreachable', message: `${to} did not answer.`, hint: null, machine: to };
      if (hereRef.current !== here) return;
      const document = 'devices.toml';
      onRequestConfirm({
        title: `Share the device list with ${shortName(to)}?`,
        doing,
        summary: html`<${Lines} of=${describePlan(planRow(sum, to, { document, move: 'send' }), sum)} />`,
        confirmLabel: 'Share',
        danger: false,
        onConfirm: async () => {
          let shared = false;
          const share = async () => {
            const send = () =>
              makeSure(from, () => link.call('fleet.sync', syncArgs(to, [document], 'send'), { on: from }), async () => {
                const now = await look();
                if (now.unreachable.includes(to)) throw null;
                // Devices that only the other one knows are not sent, and stay a difference.
                return !now.machines.some((m) => m.rows.some((r) => r.document === document && r.move !== 'get')) && {};
              });
            const sent = await change(to, 'devices', send);
            const said = readCopies(sent);
            const failed = said.find((r) => r.bad && r.document);
            if (failed) throw failed.error;
            setNotice([`${from} shared its device list with ${to}.`, ...said.flatMap((r) => [`${r.title}.`, r.hint || r.error?.message])].filter(Boolean).join(' '));
            shared = true;
            if (typeof link.learn === 'function') await link.learn().catch(() => {});
            await readAgain();
          };
          await attempt(doing, share, 'sync');
          return shared && hereRef.current === here ? goToList : null;
        },
      });
    }, 'sync');
  }

  const messages = html`
    <${Outcome} of=${error}><${Notice} error=${error} /><//>
    <${Outcome} of=${notice}><${Notice} title=${notice} kind="neutral" onDismiss=${() => setNotice(null)} /><//>
  `;

  const nodes = linkState?.nodes || [];
  const disagreements = new Map(
    (Array.isArray(linkState?.disagreements) ? linkState.disagreements : [])
      .map((d) => formatDisagreementNotice(d, technical))
      .filter(Boolean)
      .map((d) => [d.machine, d]),
  );
  const relayed = isApp ? buildRelayedConnections(linkState, snapshot) : [];
  const listed = new Set([...nodes, ...relayed].map((n) => n.node));
  for (const name of disagreements.keys()) {
    if (!listed.has(name)) relayed.push({ node: name, route: 'relay', route_via: node, relayedOnly: true });
  }

  if (route.sub === 'pair' && isApp) {
    return html`
      <${PairMachinePage}
        link=${link}
        linkState=${linkState}
        pairingController=${pairingController}
        pairingState=${pairingState}
        onConnected=${onConnected}
      />
    `;
  }

  if (route.sub === 'invite' && canInvite) {
    return html`
      <${InvitePage}
        link=${link}
        capsStore=${capsStore}
        linkState=${linkState}
        nodeInfo=${nodeInfo}
        many=${others.length > 0}
        technical=${technical}
        onDevicePaired=${loadIncoming}
      />
    `;
  }

  /** Why a page of this machine cannot be shown, while that is so. */
  const withheld = (may, words) =>
    tools?.length && !may
      ? html`<div class="empty">${words}</div>`
      : machineReach({ node }, snapshot, nodeInfo) === 'off'
        ? html`<div class="empty">${node} must be on to show this.</div>`
        : html`<${Loading} label=${`Asking ${node}`} rows=${2} />`;

  if (route.sub === 'invite') {
    return cutOff ? html`<${CutOff} />` : withheld(canInvite, `This ${deviceNoun} may not let others use ${node}.`);
  }

  if (route.sub === 'node' && route.item) {
    const entry =
      nodes.find((n) => n.node === route.item) || relayed.find((n) => n.node === route.item) || null;
    return html`
      ${messages}
      <${MachinePage}
        entry=${entry}
        isFirst=${Boolean(entry) && nodes[0] === entry}
        reach=${entry ? machineReach(entry, snapshot, nodeInfo) : 'asking'}
        disagreement=${disagreements.get(route.item) || null}
        link=${link}
        capsStore=${capsStore}
        tools=${tools}
        canSyncFrom=${(name) => canSync && name === node}
        technical=${technical}
        busy=${changing(route.item, 'devices') ? 'sync' : busy}
        onSelect=${onSelectNode
          ? (name) =>
              attempt(`Using ${name} first`, async () => {
                await onSelectNode(name);
                if (hereRef.current === here) goToList();
              }, 'select')
          : null}
        onAccept=${onAcceptIdentityChange
          ? (name, prints) => attempt(`Accepting the new identity of ${name}`, () => onAcceptIdentityChange(name, prints), 'accept')
          : null}
        onDismiss=${onDismissIdentityChange
          ? (name) => attempt(`Putting away the report about ${name}`, () => onDismissIdentityChange(name), 'dismiss')
          : null}
        onForget=${forget}
        onSync=${shareDeviceList}
      />
    `;
  }

  if (route.sub === 'incoming' && route.item) {
    const device = findIncomingDevice(incoming?.devices, route.item);
    return html`
      ${device && listError ? listFailed : null}
      <${DevicePage}
        key=${route.item}
        device=${device}
        missing=${isHeard
          ? html`<div class="empty">This device is no longer let in.</div>`
          : listError
            ? listFailed
            : withheld(canList, `This ${deviceNoun} may not see who can use ${node}.`)}
        node=${node}
        others=${others}
        tools=${tools}
        allowedSet=${allowedSet}
        whoami=${nodeInfo?.whoami}
        roles=${roles}
        rolesFailed=${rolesFailed}
        readRoles=${readRoles}
        roleDescriptions=${roleDescriptions}
        technical=${technical}
        link=${link}
        onRequestConfirm=${onRequestConfirm}
        onRead=${loadIncoming}
        onRemoved=${(text) => {
          setIncoming((now) => now && { ...now, devices: (now.devices || []).filter((d) => (d.id || d.name) !== (device.id || device.name)) });
          if (hereRef.current !== here) return text && say(text);
          setNotice(text || null);
          return goToList;
        }}
      />
    `;
  }

  const syncBanner = formatPairSyncNotice(pairNotice, technical);
  const needsLook = (n) =>
    Boolean(n.identity_changed) || isReservedNameConnection(n) || disagreements.has(n.node);
  const all = [...nodes, ...relayed];
  const machines = [...all.filter(needsLook), ...all.filter((n) => !needsLook(n))];
  const devices = [...(incoming?.devices || [])].sort(
    (a, b) => Number(Boolean(b.quarantined)) - Number(Boolean(a.quarantined)),
  );
  const invites = (incoming?.invites || []).filter((inv) => inviteTimeLeft(inv.expires) !== null);
  const whoami = nodeInfo?.whoami;

  return html`
    <div class="settings-page">
      ${messages}
      ${syncBanner
        ? html`
            <${PassingNote} onDismiss=${onDismissPairNotice}>
              <span class="update-note-text">${[syncBanner.title, syncBanner.detail].filter(Boolean).join(' ')}</span>
            <//>
          `
        : null}

      ${isApp
        ? html`
            <section>
              <h2 class="label">Machines this ${deviceNoun} can use</h2>
              ${machines.length > 0
                ? html`
                    <div class="list">
                      ${machines.map(
                        (entry) => html`
                          <${MachineRow}
                            key=${`${entry.node}:${entry.via || 'relay'}`}
                            entry=${entry}
                            first=${entry === nodes[0]}
                            reach=${machineReach(entry, snapshot, nodeInfo)}
                            disagreement=${disagreements.get(entry.node)}
                            technical=${technical}
                            busy=${busy === 'forget'}
                            onForget=${forget}
                          />
                        `,
                      )}
                    </div>
                  `
                : html`<div class="empty">No machines yet. Pair one to begin.</div>`}
              ${nodes.length === 1
                ? html`
                    <p class="hint">
                      Pair with a second machine so this device still works when ${nodes[0].node} is off.
                    </p>
                  `
                : null}
              <div class="page-actions">
                <a class="btn" href=${subHref('pair')}>Pair a machine</a>
                ${canAdd ? html`<a class="btn" href="#/settings/add-machine">Add over SSH</a>` : null}
              </div>
            </section>
          `
        : html`
            <section>
              <h2 class="label">This ${deviceNoun}</h2>
              <${Facts}
                rows=${[
                  ['Connected to', `${node || 'Unknown'}${nodeInfo?.reachable === false ? ', not answering' : ''}`],
                  ['Access', accessValue(whoami, tools, nodeInfo)],
                  ['Signed in as', whoami?.principal || nodeInfo?.principal],
                  ['Address', nodeInfo?.origin || window.location.origin],
                  technical && ['Role', whoami?.role || nodeInfo?.role],
                  technical && ['Door', whoami?.door || link.kind],
                  technical && tools.length > 0 && [
                    'Allows',
                    describeRoleAccess(whoami, tools).map(
                      (line) => html`<span class="fact-line" key=${line}>${line}</span>`,
                    ),
                  ],
                ]}
              />
              <div class="page-actions">
                <button type="button" class="btn" disabled=${Boolean(busy)} onClick=${() => forget(node)}>
                  Forget this ${deviceNoun}
                </button>
                ${canAdd ? html`<a class="btn" href="#/settings/add-machine">Add a machine</a>` : null}
              </div>
            </section>
          `}

      ${canList || canInvite
        ? html`
            <section>
              <h2 class="label">Devices that can use ${shortName(node) || 'this machine'}</h2>
              ${devices.length > 0 || invites.length > 0
                ? html`
                    <div class="list">
                      ${invites.map(
                        (inv) => html`
                          <div class="row value-row" key=${inv.id}>
                            <span class="row-pair">
                              <span class="title" dir="auto"><${FileNameSingle} name=${inviteName(inv)} lines=${2} /></span>
                              <span class="value">Invite, ${inviteTimeLeft(inv.expires)}</span>
                            </span>
                            ${canRemove
                              ? html`
                                  <button
                                    type="button"
                                    class="btn small"
                                    disabled=${changing(node, `invite ${inv.id}`) !== null}
                                    aria-busy=${changing(node, `invite ${inv.id}`) ? 'true' : undefined}
                                    aria-label=${`Cancel the invite for ${inviteName(inv)}`}
                                    onClick=${() =>
                                      attempt(`Cancelling the invite for ${inviteName(inv)}`, () =>
                                        change(node, `invite ${inv.id}`, () =>
                                          makeSure(
                                            node,
                                            () => link.call('device.remove', buildDeviceRemoveArgs(inv), { on: node }),
                                            async () => {
                                              const { invites: now = [] } = await readFrom(link, node, 'device.list');
                                              return !now.some((other) => other.id === inv.id);
                                            },
                                          ),
                                        ),
                                        'cancel',
                                      )}
                                  >
                                    Cancel
                                  </button>
                                `
                              : null}
                          </div>
                        `,
                      )}
                      ${devices.map((dev) => {
                        const state = describeIncomingDevice(dev, { roleDescriptions, node });
                        const value = technical && state.kind === 'ok' ? dev.role || state.value : state.value;
                        return html`
                          <${ValueRow}
                            key=${dev.id || dev.name}
                            href=${subHref('incoming', dev.id || dev.name)}
                            title=${dev.name}
                            value=${isOwnDevice(dev, whoami) ? `This ${deviceNoun}` : value}
                            warn=${state.warn}
                          />
                        `;
                      })}
                    </div>
                  `
                : incoming
                  ? html`<p class="hint">None yet.</p>`
                  : listError || !canList
                    ? null
                    : html`<${Loading} label=${`Asking ${node}`} rows=${2} />`}
              ${listError ? listFailed : null}
              ${canInvite
                ? html`
                    <div class="page-actions">
                      <a class="btn" href=${subHref('invite')}>Let a device in</a>
                    </div>
                  `
                : null}
            </section>
          `
        : null}
    </div>
  `;
}
