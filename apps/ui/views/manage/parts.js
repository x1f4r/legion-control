// What the screens in views/manage share: reading one thing from every machine, first-load rows,
// the lines about machines left out, and small form pieces.

import { html, useCallback, useEffect, useLayoutEffect, useRef, useState } from '../../vendor/preact-htm.js';
import { describeGaps, joinNames, unexplainedFailures } from '../../lib/manage.js';
import { extractInviteRoles, normalizeNodeRoles, parsePolicyForInvite, splitRoleDescription } from '../../lib/settings.js';
import { CutOff, Notice, Sheet, UnreadNotice, useCutOff } from '../common.js';
import { ChoiceList, Outcome } from '../connection-parts.js';
import { sayLate, useReadAgain } from '../kept.js';

export { ChoiceList };

const AT_ONCE = 6;

/**
 * Calls one read-only tool on every machine that is on. What is already known stays while it is
 * asked again, and each machine shows up as soon as it answers, below the ones that did before: what
 * is on the screen does not move away under a finger.
 */
export function useFleetRead({ capsStore, machines, tool, args, optional, onRegisterRefresh, enabled = true }) {
  const [reads, setReads] = useState(() => new Map());
  const alive = useRef(true);
  const asked = useRef(new Set());
  const turns = useRef(new Map());
  const order = useRef([]);
  // Machines where something was changed since they last answered.
  const outdated = useRef(new Set());
  const latest = useRef(null);
  latest.current = { capsStore, tool, args, optional };
  useEffect(() => () => {
    alive.current = false;
  }, []);

  const put = useCallback((name, patch) => {
    if (!alive.current) return;
    setReads((prev) => {
      const next = new Map(prev);
      next.set(name, { ...(prev.get(name) || {}), ...patch });
      return next;
    });
  }, []);

  const ask = useCallback(async (names) => {
    const queue = [...names];
    async function worker() {
      while (queue.length > 0) {
        const name = queue.shift();
        const { capsStore: store, tool: toolName, args: toolArgs, optional: drop } = latest.current;
        // An answer that was overtaken is from before the last change, so only the newest counts.
        const turn = (turns.current.get(name) || 0) + 1;
        turns.current.set(name, turn);
        put(name, { busy: true });
        const read = await store.call(toolName, toolArgs || {}, { on: name, optional: drop || [] }).then(
          ({ value }) => ({ value, error: null }),
          (error) => ({ error }),
        );
        if (turns.current.get(name) !== turn) continue;
        // What was there before a change is not shown as if it still were.
        if (read.error && outdated.current.has(name)) read.value = undefined;
        else if (!read.error) outdated.current.delete(name);
        put(name, { busy: false, ...read });
      }
    }
    await Promise.all(Array.from({ length: Math.min(AT_ONCE, queue.length) }, worker));
  }, [put]);

  const on = machines.filter((m) => m.reachable).map((m) => m.name);
  const key = enabled ? on.join('\n') : '';
  useEffect(() => {
    if (!enabled) return;
    for (const name of asked.current) if (!on.includes(name)) asked.current.delete(name);
    const fresh = on.filter((name) => !asked.current.has(name));
    for (const name of fresh) asked.current.add(name);
    ask(fresh);
  }, [key, enabled, ask]);

  const reload = useCallback(
    (names) => ask(Array.isArray(names) ? names : key.split('\n').filter(Boolean)),
    [ask, key],
  );
  useReadAgain((name) => {
    if (!asked.current.has(name)) return null;
    outdated.current.add(name);
    return ask([name]);
  });
  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => reload());
  }, [onRegisterRefresh, reload]);

  // Without the ones that went off: those come back at the end.
  const settled = on.filter((name) => reads.get(name)?.value !== undefined || reads.get(name)?.error);
  const still = order.current.filter((name) => settled.includes(name));
  order.current = [...still, ...settled.filter((name) => !still.includes(name))];
  const shown = new Map([...new Set([...order.current, ...on])].filter((name) => reads.has(name)).map((name) => [name, reads.get(name)]));
  return {
    reads: shown,
    reload,
    /** Nothing has answered yet. */
    waiting: enabled && (on.length > 0 ? settled.length === 0 : machines.some((m) => m.asking && !m.unanswered)),
    /** Some machines have answered and some have not, or not even said whether they are on. */
    pending: machines
      .filter((m) => (m.reachable ? !settled.includes(m.name) : m.asking && !m.unanswered))
      .map((m) => m.name),
  };
}

/** Whether this device may use `tool` on `machine`. */
export function mayUse({ capsStore, allowedSet, nodeInfo }, machine, tool) {
  const entry = capsStore?.get?.(machine);
  if (entry?.status === 'known') {
    return entry.toolMap.has(tool) && (entry.allowedSet ? entry.allowedSet.has(tool) : true);
  }
  return machine === nodeInfo?.node && allowedSet ? allowedSet.has(tool) : false;
}

/** Rows in the shape of what is coming. They say so in words only when it takes a while. */
export function Waiting({ rows = 3, children }) {
  if (useCutOff()) return html`<${CutOff} />`;
  return html`
    <div class="manage-wait" role="status">
      ${Array.from({ length: rows }, (_, i) => html`<div key=${i} class="row" aria-hidden="true"><span class="body"><i></i><i></i></span></div>`)}
      <p>${children}</p>
    </div>
  `;
}

/** Which machines are not part of what is shown, and why. */
export function Gaps({ machines, reads, pending = [], onRetry = null, children = null }) {
  const lines = describeGaps(machines, reads);
  const failed = unexplainedFailures(machines, reads);
  const cutOff = useCutOff();
  const hasNothing = machines.length > 0 && ![...reads.values()].some((read) => read.value !== undefined);
  const silent = cutOff ? [] : machines.filter((m) => m.unanswered && !m.reachable).map((m) => m.name);
  if (silent.length) lines.push(`Can't reach ${joinNames(silent)} right now.`);
  const waitsFor = cutOff ? [] : pending;
  return html`
    ${cutOff && hasNothing ? html`<${CutOff} />` : null}
    ${failed.map(
      ({ machines: names, error }) =>
        html`<${UnreadNotice} key=${names.join()} error=${{ ...error, machine: joinNames(names) }} onRetry=${() => onRetry?.(names)} />`,
    )}
    ${lines.length || waitsFor.length || children
      ? html`
          <div class="manage-gaps">
            ${waitsFor.length ? html`<p>Waiting for ${waitsFor.join(', ')}…</p>` : null}
            ${lines.map((line) => html`<p key=${line}>${line}</p>`)}
            ${children}
          </div>
        `
      : null}
  `;
}

/** One line that says how things stand, before the details. */
export function Headline({ level = 'ok', busy = false, children, action = null }) {
  return html`
    <div class="manage-head">
      <p class=${`manage-say ${level}`} role="status" aria-busy=${String(busy)}>${children}</p>
      ${action}
    </div>
  `;
}

/** A sheet with a form: Enter sends it, and it stays open with the reason when it fails. `locked`: what it is about is being changed. */
export function FormSheet({ title, submit, onSubmit, onClose, children, ready = true, locked = false, danger = false }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const alive = useRef(true);
  const form = useRef(null);
  const typed = useRef(false);
  useLayoutEffect(() => {
    // A keyboard that opens over the sheet hides what it asks for, so only a mouse gets the focus.
    if (window.matchMedia?.('(pointer: fine)').matches) form.current?.querySelector('input:not([type="radio"]), textarea')?.focus();
    return () => {
      alive.current = false;
    };
  }, []);
  async function send(e) {
    e.preventDefault();
    if (busy || locked || !ready) return;
    setBusy(true);
    setError(null);
    try {
      await onSubmit();
    } catch (err) {
      if (alive.current) setError(err);
      else sayLate('That was not saved.', err);
    } finally {
      if (alive.current) setBusy(false);
    }
  }
  return html`
    <${Sheet} title=${title} onClose=${busy ? () => {} : onClose} className="manage-sheet" held=${typed}>
      <form ref=${form} onInput=${() => { typed.current = true; }} onSubmit=${send} noValidate>
        <fieldset disabled=${busy || locked}>${children}</fieldset>
        <${Outcome} of=${error}><${Notice} error=${error} /><//>
        <div class="actions">
          <button type="button" class="btn" disabled=${busy} onClick=${onClose}>Cancel</button>
          <button type="submit" class=${danger ? 'btn danger' : 'btn primary'} disabled=${busy || locked || !ready}
            aria-busy=${busy ? 'true' : undefined}>
            ${submit}
          </button>
        </div>
      </form>
    <//>
  `;
}

let fieldCount = 0;

export function TextField({ label, value, onInput, problem = null, hint = null, area = false, plain = true, ...rest }) {
  const [id] = useState(() => `manage-field-${++fieldCount}`);
  const note = problem || hint;
  const props = {
    id,
    class: plain ? 'input plain' : 'input',
    value,
    onInput: (e) => onInput(e.currentTarget.value),
    autocomplete: 'off',
    autocapitalize: 'off',
    spellcheck: false,
    'aria-invalid': problem ? 'true' : undefined,
    'aria-describedby': note ? `${id}-note` : undefined,
    ...rest,
  };
  return html`
    <div class="field">
      <label for=${id} class="field-label"><span>${label}</span></label>
      ${area ? html`<textarea ...${props} rows="3"></textarea>` : html`<input type="text" ...${props} />`}
      ${note ? html`<small id=${`${id}-note`} class=${problem ? 'field-err' : ''}>${note}</small>` : null}
    </div>
  `;
}

/** What was chosen stays in the list when it is no longer offered, as the form still goes by it. */
export function SelectField({ label, value, options: offered, onChange }) {
  const [id] = useState(() => `manage-field-${++fieldCount}`);
  const options = offered.some((o) => o.value === value) ? offered : [...offered, { value, label: value }];
  if (options.length < 2) return null;
  return html`
    <div class="field">
      <label for=${id} class="field-label"><span>${label}</span></label>
      <select id=${id} class="input plain" value=${value} onChange=${(e) => onChange(e.currentTarget.value)}>
        ${options.map((o) => html`<option key=${o.value} value=${o.value}>${o.label}</option>`)}
      </select>
    </div>
  `;
}

/** Which machine a screen is about. The chosen one stays in the list when it goes off. */
export function MachineSelect({ names, value, every = false, onChange }) {
  const shown = [...new Set([...names, value].filter(Boolean))];
  if (shown.length < 2 && !(every && value)) return null;
  return html`
    <select class="input plain" aria-label="Machine" value=${value} onChange=${(e) => onChange(e.currentTarget.value)}>
      ${every ? html`<option value="">Every machine</option>` : null}
      ${shown.map((name) => html`<option key=${name} value=${name}>${name}</option>`)}
    </select>
  `;
}

/** The roles this device may hand out on `machine`, weakest first as the node lists them. */
export function useRoles({ link, machine, tools }) {
  const [state, setState] = useState({ machine: null, roles: null, error: null });
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let live = true;
    (async () => {
      let roles = null;
      try {
        roles = normalizeNodeRoles(await link.call('device.roles', {}, { on: machine }));
      } catch (error) {
        if (error?.code !== 'unknown_tool') throw error;
      }
      if (!roles) {
        const read = await link.call('config.read', { document: 'policy.toml' }, { on: machine });
        roles = extractInviteRoles(parsePolicyForInvite(read?.content || ''), null, { tools });
      }
      if (live) setState({ machine, roles, error: null });
    })().catch((error) => {
      if (live) setState({ machine, roles: null, error });
    });
    return () => {
      live = false;
    };
  }, [link, machine, attempt]);
  const current = state.machine === machine ? state : { roles: null, error: null };
  return {
    error: current.error,
    roles: current.roles,
    readRoles: () => setAttempt((n) => n + 1),
    // The same words as where a paired device gets its access.
    options: (current.roles || []).map((r) => {
      const { title, detail } = splitRoleDescription(r.description, r.name);
      return { value: r.name, label: title, detail };
    }),
  };
}
