// Power: the button in a machine's header, the menu it opens, and the request it asks to confirm.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { powerChoices } from '../lib/actions.js';
import { machineRefused } from '../lib/activity.js';
import { ACTION_TIMEOUT_MS, callWithTimeout } from '../lib/fleet.js';
import { formatBusyReasonLines, shortName } from '../lib/format.js';
import { formatPendingPower } from '../lib/machine-monitor.js';
import { describePowerConfirm } from '../lib/schema.js';
import { keepState } from './kept.js';
import { Menu } from './menu.js';

const OPEN_EVENT = 'legion:open-power';
const PENDING_VERBS = { restart: 'restarts', shutdown: 'shuts down', sleep: 'goes to sleep' };

/** What is being sent to each machine, `{ doing }`. Until it has answered, nothing else is. */
const sending = keepState();

/** Calls `open(machineName)` when any power button is pressed. Returns the unsubscribe. */
export function onOpenPower(open) {
  const listener = (e) => open(e.detail);
  window.addEventListener(OPEN_EVENT, listener);
  return () => window.removeEventListener(OPEN_EVENT, listener);
}

export function PowerButton({ machine }) {
  // What can be done about one that is off stands on its page.
  if (!machine?.reachable || machineRefused(machine)) return null;
  const pending = Boolean(machine.power?.pending);
  return html`
    <button
      type="button"
      class=${pending ? 'btn icon power-button pending' : 'btn icon power-button'}
      aria-label=${`Power, ${machine.name}`}
      title="Power"
      aria-haspopup="dialog"
      onClick=${() => window.dispatchEvent(new CustomEvent(OPEN_EVENT, { detail: machine.name }))}
    >
      <${Icon} name="power" />
    </button>
  `;
}

/** The confirm sheet's request for one power choice. A refusal is shown in the sheet itself. */
export function powerRequest({ machine, choice, link, onDone }) {
  const { tool, args } = choice;
  const jobs = Array.isArray(machine.jobs) ? machine.jobs : [];
  const copy = describePowerConfirm(tool, machine.name, args, jobs, machine.busyReasons || []);
  const call = (more) => callWithTimeout(link, tool, { ...args, ...more }, { on: machine.name }, ACTION_TIMEOUT_MS);
  const send = async (more) => {
    sending.patch(machine.name, { doing: copy.doing });
    try {
      onDone(await call(more));
    } finally {
      sending.patch(machine.name, { doing: null });
    }
  };
  return {
    title: copy.title,
    doing: copy.doing,
    summary: copy.summary,
    jobs,
    target: machine.name,
    targetName: machine.name,
    args,
    tool,
    effect: 'power',
    confirmLabel: copy.confirmLabel,
    canDryRun: true,
    onDryRun: () => call({ dry_run: true }),
    onConfirm: () => send({ dry_run: false }),
    forceLabel: describePowerConfirm(tool, machine.name, { ...args, into: undefined, force: true }).confirmLabel,
    onForce: () => send({ force: true }),
  };
}

/** "tower restarts in 3 s", for the moment after an action was accepted. */
export function pendingSentence(machine, result) {
  const name = shortName(machine);
  const verb = PENDING_VERBS[result?.action];
  if (!verb) return `Sent to ${name}`;
  const into = result.into ? ` into ${result.into}` : '';
  return Number.isFinite(result.in_s) ? `${name} ${verb}${into} in ${result.in_s} s` : `${name} ${verb}${into}`;
}

export function PowerMenu({ machine, link, allowedSet, whoami, technical, wakePending, onChoose, onCancelPending, onClose }) {
  const [status, setStatus] = useState(null);
  const aliveRef = useRef(true);
  const reachable = Boolean(machine.reachable);
  const { doing = null } = sending.use(machine.name, (state) => Boolean(state.doing));

  useEffect(() => {
    aliveRef.current = true;
    if (reachable) {
      link
        .call('power.status', {}, { on: machine.name })
        .then((res) => {
          if (aliveRef.current && res) setStatus({ ...res, at: Date.now() });
        })
        .catch(() => {});
    }
    return () => {
      aliveRef.current = false;
    };
  }, [machine.name, reachable]);

  const power = status || machine.power || null;
  const { state, items, pending, canCancel } = powerChoices(
    { ...machine, power },
    { allowedSet, whoami, technical, wakePending },
  );
  const refused = items.filter((c) => c.reason);
  const reasons = [...new Set(refused.map((c) => c.reason))];
  const pendingText = pending
    ? formatPendingPower(pending, { fetchedAt: power?.at, nowMs: Date.now() })
    : null;
  const facts = [];
  if (technical && state === 'on' && status) {
    const busy = formatBusyReasonLines(status.busy?.reasons).join('; ');
    facts.push(
      `${status.busy?.state || 'unknown'}${busy ? `: ${busy}` : ''}`,
      ...(status.system ? [status.system] : []),
      `sudo ${status.sudo ? 'yes' : 'no'}`,
    );
  }

  const list = items.map((c) => ({
    key: c.key,
    label: c.label,
    disabled: Boolean(c.reason || doing),
    onSelect: () => onChoose(machine, c),
  }));
  if (pending && canCancel) {
    list.push({ key: 'cancel', label: `Cancel ${pending.action || ''}`.trim(), onSelect: () => onCancelPending(machine) });
  }

  return html`
    <${Menu}
      title=${machine.name}
      anchor=${() => document.querySelector('.power-button')}
      items=${list}
      onClose=${onClose}
      note=${reasons.length > 0 ? reasons.join('. ') : null}
    >
      ${doing ? html`<p class="menu-state" role="status">${doing}…</p>` : null}
      ${state === 'refused'
        ? html`<p class="menu-state">Refused this device</p>`
        : state === 'asking'
        ? html`<p class="menu-state">${machine.unanswered ? 'Not reachable' : 'Checking…'}</p>`
        : state === 'waking'
          ? html`<p class="menu-state">Waiting for it to answer</p>`
          : pendingText
            ? html`<p class="menu-state pending" role="status">${pendingText}</p>`
            : null}
      ${facts.length > 0 ? html`<p class="menu-state mono">${facts.join(', ')}</p>` : null}
    <//>
  `;
}
