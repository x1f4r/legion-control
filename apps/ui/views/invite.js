// Settings > Connections > Let a device in: choose who and what it may do, then show the code.

import { html, useEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { Choices, CopyButton, Loading, Notice, QrCode, UnreadNotice } from './common.js';
import { Facts, LIST_HREF, Outcome, OwnerSwitch, RoleChoice } from './connection-parts.js';
import { keepState, say, sayLate } from './kept.js';
import { describeRolePlain } from '../lib/activity.js';
import { shortName } from '../lib/format.js';
import { joinNames, makeSure, readFrom } from '../lib/manage.js';
import { MAX_QR_BYTES } from '../lib/qr.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import {
  buildDeviceInviteArgs,
  extractInviteRoles,
  formatInvitedDeviceSyncNotice,
  isInviteOwnerStrength,
  normalizeNodeRoles,
  parsePolicyForInvite,
  splitRoleDescription,
  summarizeInvitedDeviceFleet,
} from '../lib/settings.js';

function lowerFirst(text) {
  const s = String(text || '');
  return s.charAt(0).toLowerCase() + s.slice(1);
}

/** One identity for a device's list entry, whatever the machine sent for it. */
function deviceKey(d) {
  return d?.id || d?.fingerprint || `${d?.name || ''}:${d?.principal || ''}`;
}

/**
 * By machine, the invite made last, `{ busy, invite, before }`: its code comes only once. It is shown again
 * for as long as the machine still has it open. `busy` while one is being made, also when its page was left.
 */
const made = keepState();

export function InvitePage({
  link,
  capsStore = null,
  linkState,
  nodeInfo,
  many = false,
  technical,
  onDevicePaired,
}) {
  // A new function with every render of the app, which must not start the wait again.
  const onDevicePairedRef = useRef(onDevicePaired);
  onDevicePairedRef.current = onDevicePaired;
  const shown = useRef(true);
  useEffect(() => () => {
    shown.current = false;
  }, []);
  const availableNodes = useMemo(
    () => (linkState?.nodes || []).map((n) => n?.node).filter(Boolean),
    [linkState],
  );
  const initialTarget = nodeInfo?.node || availableNodes[0] || '';
  const [targetNode, setTargetNode] = useState(initialTarget);

  useEffect(() => {
    if (!targetNode && initialTarget) {
      setTargetNode(initialTarget);
    } else if (targetNode && availableNodes.length > 0 && !availableNodes.includes(targetNode)) {
      setTargetNode(initialTarget);
    }
  }, [targetNode, initialTarget, availableNodes]);

  // Load tool catalogue, caller identity, and existing devices strictly from `targetNode`.
  // Never fall back to another machine's tool catalogue, permissions, or device list.
  const [catalog, setCatalog] = useState({
    status: 'loading',
    node: '',
    tools: [],
    error: null,
  });
  const [targetWhoami, setTargetWhoami] = useState(null);
  const [targetDevices, setTargetDevices] = useState([]);
  const [attempt, setAttempt] = useState(0);
  const tryAgain = () => setAttempt((n) => n + 1);

  useEffect(() => {
    if (!targetNode || (!capsStore && typeof link.tools !== 'function')) {
      setCatalog({ status: 'error', node: targetNode, tools: [], error: null });
      setTargetWhoami(null);
      setTargetDevices([]);
      return;
    }
    let alive = true;
    // What a new try finds replaces what is there; another machine starts anew.
    setCatalog((prev) => (prev.node === targetNode ? prev : { status: 'loading', node: targetNode, tools: [], error: null }));

    const toolsPromise = capsStore
      ? capsStore.ensure(targetNode).then(
          (entry) => ({ ok: true, list: Array.isArray(entry?.tools) ? entry.tools : [] }),
          (err) => ({ ok: false, error: err }),
        )
      : link.tools({ on: targetNode }).then(
          (list) => ({ ok: true, list: Array.isArray(list) ? list : [] }),
          (err) => ({ ok: false, error: err }),
        );

    const kept = made.get(targetNode);
    Promise.all([
      toolsPromise,
      readFrom(link, targetNode, 'meta.whoami').catch(() => null),
      kept.invite && readFrom(link, targetNode, 'device.list').catch(() => null),
    ]).then(([toolsRes, whoamiRes, listRes]) => {
      if (!alive) return;
      if (kept.invite && Date.now() < kept.invite.expiresAt && listRes?.invites?.some((inv) => inv?.id === kept.invite.id)) {
        beforeDeviceKeysRef.current = kept.before;
        setInviteRes(kept.invite);
      }
      setTargetWhoami(whoamiRes && (!whoamiRes.node || whoamiRes.node === targetNode) ? whoamiRes : null);
      if (toolsRes.ok && toolsRes.list.length > 0) {
        setCatalog({ status: 'ready', node: targetNode, tools: toolsRes.list, error: null });
      } else {
        setCatalog({
          status: 'error',
          node: targetNode,
          tools: [],
          error: toolsRes.ok ? null : toolsRes.error,
        });
      }
    });

    return () => {
      alive = false;
    };
  }, [link, capsStore, targetNode, attempt]);

  const targetToolsReady = catalog.status === 'ready' && catalog.node === targetNode;
  const activeTools = targetToolsReady ? catalog.tools : [];
  const targetAllowedSet = useMemo(
    () => (Array.isArray(targetWhoami?.tools) ? new Set(targetWhoami.tools) : null),
    [targetWhoami],
  );
  const inviteSpec = useMemo(() => activeTools.find((t) => t.name === 'device.invite'), [activeTools]);
  const inviteProps = inviteSpec?.input_schema?.properties || {};
  const roleProp = inviteProps.role || null;
  const hasNameProp = Boolean(inviteProps.name);
  const hasAllowOwner = Boolean(inviteProps.allow_owner);
  const defaultIdentity = targetWhoami?.principal || 'phone';
  const hasDeviceRolesTool = Boolean(activeTools.find((t) => t.name === 'device.roles'));
  const canReadPolicy =
    Boolean(activeTools.find((t) => t.name === 'config.read')) &&
    (!targetAllowedSet || targetAllowedSet.has('config.read'));
  const canListDevices =
    Boolean(activeTools.find((t) => t.name === 'device.list')) &&
    (!targetAllowedSet || targetAllowedSet.has('device.list'));

  useEffect(() => {
    if (!targetToolsReady || !canListDevices || !targetNode) {
      setTargetDevices([]);
      return;
    }
    let alive = true;
    readFrom(link, targetNode, 'device.list')
      .then((res) => {
        if (alive) setTargetDevices(Array.isArray(res?.devices) ? res.devices : []);
      })
      .catch(() => {
        if (alive) setTargetDevices([]);
      });
    return () => {
      alive = false;
    };
  }, [link, targetNode, targetToolsReady, canListDevices]);

  const [principal, setPrincipal] = useState(defaultIdentity);
  const [deviceLabel, setDeviceLabel] = useState('');
  const [validMinutes, setValidMinutes] = useState(15);
  const [role, setRole] = useState(roleProp?.default || '');
  const [roleTouched, setRoleTouched] = useState(false);
  const [allowOwner, setAllowOwner] = useState(false);
  const [nodeRoles, setNodeRoles] = useState(null);
  const [policy, setPolicy] = useState(null);
  const [rolesStatus, setRolesStatus] = useState('idle'); // 'idle' | 'loading' | 'ready' | 'refused' | 'failed'
  const [rolesError, setRolesError] = useState(null);
  const [error, setError] = useState(null);
  const [inviteRes, setInviteRes] = useState(null);
  const [pairedDelivery, setPairedDelivery] = useState(null);
  const [ended, setEnded] = useState(false);
  const beforeDeviceKeysRef = useRef(new Set());
  const { busy = false, invite = null, before = null } = made.use(targetNode, () => true);
  const makingOn = useRef(null);
  useEffect(() => {
    if (!busy && invite && makingOn.current === targetNode) {
      beforeDeviceKeysRef.current = before;
      setInviteRes(invite);
    }
    makingOn.current = busy ? targetNode : null;
  }, [busy, targetNode]);

  // Load roles from `device.roles` on the target machine when offered; otherwise fall back to
  // reading `policy.toml` on that same named machine. Never guess if both are refused/unavailable.
  useEffect(() => {
    if (!targetToolsReady || !targetNode || (!hasAllowOwner && !roleProp)) {
      setNodeRoles(null);
      setPolicy(null);
      setRolesStatus('idle');
      return;
    }
    let alive = true;
    setRolesStatus((prev) => (prev === 'failed' ? prev : 'loading'));
    setNodeRoles(null);
    setPolicy(null);

    async function loadRoles() {
      if (hasDeviceRolesTool) {
        try {
          const res = await readFrom(link, targetNode, 'device.roles');
          if (!alive) return;
          const parsed = normalizeNodeRoles(res);
          if (parsed) {
            setNodeRoles(parsed);
            setRolesStatus('ready');
            return;
          }
        } catch (err) {
          if (!alive) return;
          if (err?.code === 'denied') {
            setRolesStatus('refused');
            return;
          }
          if (err?.code !== 'unknown_tool') {
            setRolesError(err);
            setRolesStatus(roleProp ? 'failed' : 'idle');
            return;
          }
          // An older Legion has no such tool. Its roles are in policy.toml.
        }
      }

      if (!canReadPolicy) {
        if (alive) setRolesStatus(roleProp ? 'refused' : 'idle');
        return;
      }

      try {
        const res = await readFrom(link, targetNode, 'config.read', { document: 'policy.toml' });
        if (!alive) return;
        if (res?.exists && typeof res.content === 'string') {
          setPolicy(parsePolicyForInvite(res.content));
          setRolesStatus('ready');
        } else {
          setPolicy(null);
          setRolesStatus(roleProp ? 'refused' : 'idle');
        }
      } catch (err) {
        if (!alive) return;
        setPolicy(null);
        setRolesError(err);
        setRolesStatus(!roleProp ? 'idle' : err?.code === 'denied' ? 'refused' : 'failed');
      }
    }

    loadRoles();
    return () => {
      alive = false;
    };
  }, [link, targetNode, targetToolsReady, hasAllowOwner, roleProp, hasDeviceRolesTool, canReadPolicy, attempt]);

  const roleOptions = useMemo(() => {
    if (Array.isArray(nodeRoles)) return nodeRoles;
    if (!policy && !(Array.isArray(roleProp?.enum) && roleProp.enum.length > 0)) return [];
    return extractInviteRoles(policy, roleProp, {
      allowOwner: hasAllowOwner,
      tools: activeTools,
      technical,
    });
  }, [nodeRoles, policy, roleProp, hasAllowOwner, activeTools, technical]);

  useEffect(() => {
    if (!roleTouched && hasNameProp && roleProp && !role && roleOptions.length > 0) {
      const nonOwner = roleOptions.find((opt) => !opt.ownerStrength);
      setRole((nonOwner || roleOptions[0]).name);
    }
  }, [roleTouched, hasNameProp, roleProp, role, roleOptions]);

  const selectedRoleOption = useMemo(
    () => roleOptions.find((opt) => opt.name === role.trim()) || null,
    [roleOptions, role],
  );
  // Until the roles are known and the first is chosen, an invite would silently share an existing identity.
  const rolesPending =
    Boolean(roleProp) &&
    (['idle', 'loading', 'failed'].includes(rolesStatus) || (hasNameProp && !role && !roleTouched && roleOptions.length > 0));
  const usesRoleName = Boolean(hasNameProp && roleProp && (role.trim() || rolesPending));
  const activeLabel = usesRoleName ? deviceLabel : principal;
  const wantsOwner = Boolean(
    hasAllowOwner &&
      (usesRoleName && selectedRoleOption
        ? selectedRoleOption.ownerStrength
        : isInviteOwnerStrength({
            label: activeLabel,
            role,
            usesRoleName,
            policy,
            whoami: targetWhoami,
            incomingDevices: targetDevices,
          })),
  );

  useEffect(() => {
    if (!wantsOwner) setAllowOwner(false);
  }, [wantsOwner]);

  // Poll device.list on the exact same named target machine while an invite is open; once it is
  // consumed, fan out device.list to show which machines received the new device.
  useEffect(() => {
    if (!inviteRes?.id || !canListDevices || !targetNode || pairedDelivery) return undefined;
    let alive = true;
    let checking = false;
    const intervalMs = link?.mockFlags ? 250 : 1500;
    const inviteNode = inviteRes.targetNode || targetNode;

    async function poll() {
      if (!alive || checking) return;
      checking = true;
      try {
        const res = await readFrom(link, inviteNode, 'device.list');
        if (!alive || !res) return;
        const invites = Array.isArray(res.invites) ? res.invites : [];
        const stillPending = invites.some((inv) => inv?.id === inviteRes.id);
        if (stillPending) return;

        const devices = Array.isArray(res.devices) ? res.devices : [];
        const before = beforeDeviceKeysRef.current;
        const added =
          devices.find((d) => !before.has(deviceKey(d))) ||
          // A device that was on the list already may have used it, but only while it was valid:
          // an invite also goes from the list when it runs out.
          (Date.now() < inviteRes.expiresAt &&
            devices.find(
              (d) =>
                (inviteRes.principal && d?.principal === inviteRes.principal) ||
                (inviteRes.requestedLabel && d?.name === inviteRes.requestedLabel),
            )) ||
          null;
        // Cancelled, or run out.
        if (!added) {
          if (Array.isArray(res.invites)) setEnded(true);
          return;
        }

        let summary = null;
        try {
          // One machine that does not answer must not hold back that the device is in.
          const allRes = await Promise.race([
            link.call('device.list', {}, { on: 'all' }),
            new Promise((_, giveUp) => setTimeout(giveUp, 3000)),
          ]);
          if (alive && allRes?.results) {
            summary = summarizeInvitedDeviceFleet(allRes, added);
          }
        } catch {
          summary = { received: inviteNode ? [inviteNode] : [], pending: [] };
        }
        if (!alive) return;
        setPairedDelivery({
          deviceName: added.name || inviteRes.requestedLabel || 'New device',
          summary: summary || { received: inviteNode ? [inviteNode] : [], pending: [] },
        });
        onDevicePairedRef.current?.();
      } catch {
        // Ignore transient poll failures while waiting for the other device to pair.
      } finally {
        checking = false;
      }
    }

    let timer = null;
    const stopTimer = () => {
      if (timer !== null) {
        window.clearInterval(timer);
        timer = null;
      }
    };
    const startTimer = () => {
      if (timer === null && alive && isForegroundVisible(link)) {
        timer = window.setInterval(() => {
          if (!isForegroundVisible(link)) {
            stopTimer();
            return;
          }
          poll();
        }, intervalMs);
      }
    };

    startTimer();
    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (!alive) return;
      if (!visible) {
        stopTimer();
      } else {
        startTimer();
        poll();
      }
    });
    return () => {
      alive = false;
      unsubVis();
      stopTimer();
    };
  }, [inviteRes, canListDevices, targetNode, pairedDelivery, link]);

  useEffect(() => {
    setEnded(false);
    if (!inviteRes?.expiresAt) return undefined;
    const check = () => Date.now() >= inviteRes.expiresAt && setEnded(true);
    const timer = window.setInterval(check, 5000);
    return () => window.clearInterval(timer);
  }, [inviteRes]);

  function startOver() {
    made.patch(targetNode, { invite: null });
    setInviteRes(null);
    setPairedDelivery(null);
    setError(null);
  }

  async function onCreate(e) {
    e.preventDefault();
    const who = activeLabel.trim();
    if (rolesPending || !who || !targetNode || !targetToolsReady || !inviteSpec) return;
    made.patch(targetNode, { busy: true, invite: null });
    setError(null);
    setPairedDelivery(null);
    try {
      let beforeKeys = new Set((targetDevices || []).map(deviceKey));
      const list = () => readFrom(link, targetNode, 'device.list');
      let before = null;
      if (canListDevices) {
        try {
          before = await list();
          if (Array.isArray(before?.devices)) {
            setTargetDevices(before.devices);
            beforeKeys = new Set(before.devices.map(deviceKey));
          }
        } catch {
          // Keep target-scoped device snapshot.
        }
      }

      const args = buildDeviceInviteArgs(inviteSpec, {
        label: who,
        role,
        validMinutes,
        allowOwner: wantsOwner && allowOwner,
      });
      // An invite is shown only once, so one whose answer was lost is taken back.
      const res = await makeSure(targetNode, () => link.call('device.invite', args, { on: targetNode }), async () => {
        if (!before) throw null;
        const known = new Set((before.invites || []).map((inv) => inv.id));
        for (const { id } of ((await list()).invites || []).filter((inv) => !known.has(inv.id))) {
          await link.call('device.remove', { id }, { on: targetNode });
        }
      });
      const invite = {
        ...res,
        validMinutes,
        requestedLabel: who,
        targetNode,
        expiresAt: Date.now() + validMinutes * 60_000,
        roleDescription: selectedRoleOption?.description || null,
      };
      made.patch(targetNode, { invite, before: beforeKeys });
      if (!made.watched(targetNode)) say(`The invite for ${who} is made. It is under Let a device in.`);
    } catch (err) {
      if (shown.current) setError(err);
      else sayLate(`Making an invite on ${targetNode}`, err);
    } finally {
      made.patch(targetNode, { busy: false });
      // Nobody saw its code, so it has to be on the list, where it can be cancelled.
      if (!shown.current) onDevicePairedRef.current?.();
    }
  }

  const where = shortName(targetNode) || 'this machine';
  const rolesRefused = Boolean(roleProp && rolesStatus === 'refused' && roleOptions.length === 0);

  if (pairedDelivery) {
    const delivery = formatInvitedDeviceSyncNotice(
      pairedDelivery.deviceName,
      pairedDelivery.summary,
      technical,
    );
    return html`
      <div class="invite-done" role="status">
        <span class="invite-tick" aria-hidden="true"><${Icon} name="check" /></span>
        <strong>${delivery.title}</strong>
        ${delivery.detail ? html`<p>${delivery.detail}</p>` : null}
        <div class="page-actions">
          <a class="btn primary" href=${LIST_HREF}>Done</a>
          <button type="button" class="btn" onClick=${startOver}>Invite another</button>
        </div>
      </div>
    `;
  }

  if (inviteRes?.invite) {
    const access = splitRoleDescription(
      inviteRes.roleDescription || describeRolePlain(inviteRes.role),
      inviteRes.role,
    );
    const until = new Date(inviteRes.expiresAt);
    const untilText =
      until.toDateString() === new Date().toDateString()
        ? until.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })
        : until.toLocaleString([], { weekday: 'long', hour: 'numeric', minute: '2-digit' });
    return html`
      <div class="invite-code" data-hold>
        ${ended
          ? html`
              <div class="invite-expired" role="status">
                <strong>This invite no longer works</strong>
              </div>
            `
          : html`
              ${inviteRes.invite.length > MAX_QR_BYTES
                ? html`<p class="invite-how">Paste this line in the Legion app on ${inviteRes.requestedLabel}</p>`
                : html`
                    <p class="invite-how">Scan it with the Legion app on ${inviteRes.requestedLabel}</p>
                    <${QrCode} text=${inviteRes.invite} label="Pairing invite QR code" />
                    <p class="hint">Or paste this line there</p>
                  `}
              <div class="command-line invite-line">
                <code>${inviteRes.invite}</code>
                <${CopyButton} text=${inviteRes.invite} label="Copy invite" iconOnly=${true} />
              </div>
            `}
        <${Facts}
          rows=${[
            !ended && ['Works', `Once, until ${untilText}`],
            ['Access', access.detail ? `${access.title}: ${lowerFirst(access.detail)}` : access.title],
            inviteRes.fleet_peers?.length > 0 && ['Opens', joinNames([inviteRes.targetNode, ...inviteRes.fleet_peers])],
            technical && ['Principal', inviteRes.principal],
            technical && ['Role', inviteRes.role],
          ]}
        />
        <div class="page-actions">
          <button
            type="button"
            class=${ended ? 'btn primary' : 'btn'}
            onClick=${startOver}
          >
            Make a new invite
          </button>
        </div>
      </div>
    `;
  }

  function chooseRole(next) {
    setRoleTouched(true);
    setRole(next);
    setAllowOwner(false);
  }

  const machineField =
    availableNodes.length > 1
      ? html`
          <label class="field">
            <span>Machine</span>
            <select
              value=${targetNode}
              disabled=${busy}
              onChange=${(e) => {
                setTargetNode(e.target.value);
                setRole('');
                setRoleTouched(false);
                setAllowOwner(false);
                setError(null);
              }}
            >
              ${availableNodes.map((name) => html`<option key=${name} value=${name}>${name}</option>`)}
            </select>
          </label>
        `
      : null;

  if (catalog.status !== 'ready' || !inviteSpec) {
    return html`
      <div class="settings-page">
        ${machineField}
        ${catalog.status === 'loading'
          ? html`<p class="hint" role="status">Asking ${where}…</p>`
          : catalog.status === 'error'
            ? html`
                <${UnreadNotice}
                  error=${catalog.error || {}}
                  title=${`Could not read what ${where} supports right now.`}
                  hint=${technical && catalog.error?.message ? catalog.error.message : null}
                  onRetry=${tryAgain}
                  alone=${true}
                />
              `
            : html`<${Notice} title=${`${where} does not offer device invites for this account.`} />`}
      </div>
    `;
  }

  return html`
    <form class="settings-page" onSubmit=${onCreate}>
      ${machineField}

      <label class="field">
        <span>${usesRoleName || role.trim() ? 'Name for this device' : 'Same access as'}</span>
        <input
          type="text"
          value=${activeLabel}
          autocomplete="off"
          autocapitalize="off"
          spellcheck="false"
          disabled=${busy}
          onInput=${(e) => {
            if (usesRoleName) setDeviceLabel(e.target.value);
            else setPrincipal(e.target.value);
            setAllowOwner(false);
          }}
          placeholder=${usesRoleName ? 'tablet' : defaultIdentity}
          required
        />
        ${usesRoleName || role.trim() ? null : html`<small>A name ${where} already knows.</small>`}
      </label>

      ${roleProp
        ? html`
            <h2 class="label">${many ? 'Access to all your machines' : 'Access'}</h2>
            ${rolesRefused
              ? html`
                  <${Notice}
                    title=${`This device may not see the roles on ${where}; ask the owner.`}
                  />
                `
              : rolesStatus === 'failed'
                ? html`<${UnreadNotice} error=${rolesError} onRetry=${tryAgain} />`
              : roleOptions.length > 0
                ? html`
                    <${RoleChoice}
                      options=${hasNameProp
                        ? [
                            ...roleOptions,
                            {
                              name: '',
                              description: 'Share an existing identity, same access as a device it already knows',
                            },
                          ]
                        : roleOptions}
                      value=${role}
                      disabled=${busy}
                      showNames=${technical}
                      onChange=${chooseRole}
                    />
                  `
                : rolesPending
                  ? html`<${Loading} label=${`Asking ${where}`} rows=${2} />`
                  : html`
                      <label class="field">
                        <span class="sr">Role</span>
                        <input
                          type="text"
                          value=${role}
                          disabled=${busy}
                          onInput=${(e) => chooseRole(e.target.value)}
                          placeholder="role name"
                        />
                        ${hasNameProp
                          ? html`<small>Leave empty to share an existing identity instead.</small>`
                          : null}
                      </label>
                    `}
          `
        : null}
      ${wantsOwner ? html`<${OwnerSwitch} checked=${allowOwner} disabled=${busy} onChange=${setAllowOwner} />` : null}

      <div class="setting">
        <span class="title">Valid for</span>
        <${Choices}
          className="seg"
          aria-label="Valid for"
          value=${validMinutes}
          onChange=${setValidMinutes}
          options=${[
            { value: 15, label: '15 min' },
            { value: 60, label: '1 hour' },
            { value: 1440, label: '1 day' },
          ].map((option) => ({ ...option, disabled: busy }))}
        />
      </div>

      <${Outcome} of=${error}><${Notice} error=${error} /><//>

      <div class="page-actions">
        <button
          type="submit"
          class="btn primary"
          disabled=${busy || rolesPending || !activeLabel.trim() || !targetNode || (wantsOwner && !allowOwner)}
          aria-busy=${busy ? 'true' : undefined}
        >
          Make invite
        </button>
      </div>
    </form>
  `;
}
