// The Services section: what runs in the background on a machine, and its log.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Loading, Notice, UnreadNotice } from './common.js';
import { failedTitle, keepState, sayLate } from './kept.js';
import { NOT_SAID } from '../lib/capabilities.js';
import { plainErrorMessage } from '../lib/errors.js';
import { callWithTimeout, isSilence, READ_TIMEOUT_MS } from '../lib/fleet.js';
import { Menu, MoreButton } from './menu.js';
import { FileNameSingle } from './file-name.js';

const FILTER_FROM = 9;
const FILTER_WAIT_MS = 200;
const LIST_LIMIT = 200;
/** A service may take its time to stop. */
const ACT_TIMEOUT_MS = 120_000;

const STATE_WORDS = { running: 'Running', stopped: 'Stopped', failed: 'Failed' };
const DOTS = { running: 'dot', failed: 'dot bad', stopped: 'dot off' };
const ACTIONS = {
  'svc.start': { label: 'Start', doing: 'Starting…' },
  'svc.restart': { label: 'Restart', doing: 'Restarting…' },
  'svc.stop': { label: 'Stop', doing: 'Stopping…' },
};
/** The one action a state calls for, then the others that make sense in it. */
const FOR_STATE = {
  running: ['svc.restart', 'svc.stop'],
  stopped: ['svc.start'],
  failed: ['svc.start', 'svc.restart'],
};
const FOR_OTHER = ['svc.restart', 'svc.start', 'svc.stop'];

/** The last list of each machine, so coming back to it shows something at once. */
const seen = new Map();
/** The filter and the open log: a phone that is turned builds this screen anew. */
const view = keepState();
/**
 * What happens on each machine: `{ busy, failure, listError, answer, said }`. `answer` is what a
 * search brought, `{ needle, services }` or `{ needle, error }`; `said` is how the last action ended, to be heard.
 */
const works = keepState();
/** The newest reading of each machine. What an earlier one still brings is older and dropped. */
const reading = new Map();

const keyOf = (svc) => `${svc.scope}:${svc.name}`;

/**
 * Failed services first, then the machine's own order. Later lists keep the order of the first, so
 * a row never moves away from the finger that pressed it.
 */
export function orderServices(services, known = []) {
  const at = new Map(known.map((svc, i) => [keyOf(svc), i]));
  const rank = (svc) => at.get(keyOf(svc)) ?? known.length + (svc.state === 'failed' ? 0 : 1);
  return services
    .map((svc, i) => ({ svc, i, rank: rank(svc) }))
    .sort((a, b) => a.rank - b.rank || a.i - b.i)
    .map((entry) => entry.svc);
}

/** Every row is a service; only who reads unit names needs the ending. */
const nameOf = (svc, technical) => (technical ? svc.name : svc.name.replace(/\.service$/, ''));

async function load(link, on) {
  const turn = Symbol(on);
  reading.set(on, turn);
  let listError = null;
  try {
    const res = await callWithTimeout(link, 'svc.list', { limit: LIST_LIMIT }, { on }, READ_TIMEOUT_MS);
    if (reading.get(on) !== turn) return;
    const services = Array.isArray(res?.services) ? res.services : [];
    seen.set(on, { services: orderServices(services, seen.get(on)?.services), truncated: Boolean(res?.truncated) });
  } catch (error) {
    listError = error;
  }
  if (reading.get(on) === turn) works.patch(on, { listError });
}

/** Starts, restarts or stops a service. It goes on when its screen is left. */
async function act({ link, on, technical, tool, svc }) {
  if (works.get(on).busy) return;
  const key = keyOf(svc);
  works.patch(on, { busy: { key, tool }, failure: null, said: '' });
  let state = '';
  try {
    const updated = await callWithTimeout(link, tool, { name: svc.name, scope: svc.scope }, { on }, ACT_TIMEOUT_MS);
    const merge = (held) =>
      held?.services
        ? { ...held, services: held.services.map((s) => (keyOf(s) === key ? { ...s, state: updated?.state || s.state } : s)) }
        : held;
    if (seen.has(on)) seen.set(on, merge(seen.get(on)));
    works.patch(on, { answer: merge(works.get(on).answer) });
    state = updated?.state;
  } catch (error) {
    const what = `${ACTIONS[tool].doing.replace('…', '')} ${nameOf(svc, technical)}`;
    if (works.watched(on)) works.patch(on, { failure: { key, title: failedTitle(what, error), error } });
    else sayLate(`${what} on ${on}`, error);
  }
  // Also after a failure: a restart that failed can leave it stopped.
  await load(link, on);
  if (state) state = seen.get(on)?.services.find((s) => keyOf(s) === key)?.state || state;
  works.patch(on, { busy: null, said: state && works.watched(on) ? `${nameOf(svc, technical)}: ${STATE_WORDS[state] || state}` : '' });
}

/** `isSilent`: the list above it says already that its machine does not answer. */
function ServiceLog({ machine, service, link, reloadRef, isSilent }) {
  const [log, setLog] = useState(null);
  const [error, setError] = useState(null);

  useEffect(() => {
    // The newest reading. What an earlier one still brings is older and dropped.
    let turn = 0;
    async function load() {
      turn += 1;
      const mine = turn;
      try {
        const res = await callWithTimeout(
          link,
          'svc.logs',
          { name: service.name, scope: service.scope, lines: 50 },
          { on: machine.name },
          READ_TIMEOUT_MS,
        );
        if (turn !== mine) return;
        setLog(res);
        setError(null);
      } catch (err) {
        if (turn === mine) setError(err);
      }
    }
    reloadRef.current = load;
    load();
    return () => {
      turn = 0;
      if (reloadRef.current === load) reloadRef.current = null;
    };
  }, [machine.name, service.name, service.scope, service.state]);

  const notice = error && !isSilent ? html`<${UnreadNotice} error=${error} onRetry=${() => reloadRef.current?.()} />` : null;
  if (!log && error) return notice;
  if (!log) return html`<p class="late" role="status">Loading the log</p>`;
  return html`
    ${notice}
    ${log.lines?.length
      ? html`<pre class="out wrap" aria-label=${`Log of ${service.name}`}>${log.lines.join('\n')}</pre>`
      : html`<p class="dim">The log is empty.</p>`}
  `;
}

/** `away`: what is shown while the machine is off. What broke off with it is said above that. */
export function ServicesTab({ machine, away = null, link, allowedSet, technical, onRegisterRefresh = null }) {
  const { filter = '', openKey = null } = view.use(machine.name);
  const setOpenKey = (key) => view.patch(machine.name, { openKey: key });
  const on = machine.name;
  // Failures apart from each other: a list that loaded says nothing about the action that failed on a row.
  const { busy = null, failure = null, listError = null, answer = null, said = '' } = works.use(on, (w) => Boolean(w.busy));
  // The rows come with their buttons.
  const list = allowedSet === NOT_SAID ? null : seen.get(on) || null;
  const [menu, setMenu] = useState(null);
  const logReloadRef = useRef(null);
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);
  const canAct = Object.keys(ACTIONS).some(may);
  const needle = filter.trim().toLowerCase();

  useEffect(() => {
    if (!away) load(link, on);
  }, [on, !away]);

  const matches = (s) => `${s.name} ${s.description || ''}`.toLowerCase().includes(needle);

  // The list holds the first services only. Past that, the machine does the searching, again each
  // time the list was read.
  useEffect(() => {
    if (away || !needle || !list?.truncated) return undefined;
    let alive = true;
    const timer = window.setTimeout(() => {
      callWithTimeout(link, 'svc.list', { limit: LIST_LIMIT, filter: needle }, { on }, READ_TIMEOUT_MS)
        .then((res) => {
          // Rows that are on the screen keep their places. What only the machine found goes below.
          const held = works.get(on).answer;
          const known = held?.needle === needle && held.services ? held.services : list.services.filter(matches);
          return { needle, services: orderServices(Array.isArray(res?.services) ? res.services : [], known) };
        })
        .catch((error) => ({ needle, error }))
        .then((next) => {
          if (alive) works.patch(on, { answer: next });
        });
    }, FILTER_WAIT_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [needle, on, list]);

  useEffect(() => {
    if (away || typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => Promise.all([load(link, on), logReloadRef.current?.()]));
  }, [onRegisterRefresh, on, !away]);

  const all = list?.services || [];
  const asked = needle && list?.truncated;
  const hits = asked && answer?.needle === needle ? answer : null;
  const shown = !needle
    ? all
    : hits?.services || all.filter(matches);
  const hasTwin = (svc) => all.some((s) => s !== svc && s.name === svc.name);
  /** One that exists for the user and for the system says which it is. */
  const spokenName = (svc) => `${nameOf(svc, technical)}${hasTwin(svc) ? `, ${svc.scope}` : ''}`;

  const loadError = listError || hits?.error;
  const failureNotice = (title) =>
    html`
      <${Notice}
        title=${title}
        error=${title ? null : failure.error}
        hint=${title && plainErrorMessage(failure.error, '', { technical })}
        technical=${title ? true : technical}
        onDismiss=${() => works.patch(on, { failure: null })}
      />
    `;

  if (away) return html`<div class="section">${failure ? failureNotice(failure.title) : null}${away}</div>`;
  return html`
    <div class="section">
      ${all.length >= FILTER_FROM || filter
        ? html`
            <input
              class="input plain section-filter"
              type="search"
              value=${filter}
              onInput=${(e) => view.patch(machine.name, { filter: e.target.value })}
              placeholder="Filter services"
              aria-label="Filter services"
            />
          `
        : null}
      ${loadError ? html`<${UnreadNotice} error=${loadError} onRetry=${() => Promise.all([load(link, on), logReloadRef.current?.()])} />` : null}
      ${/* Its row may be filtered out. */ failure && !shown.some((svc) => keyOf(svc) === failure.key) ? failureNotice(failure.title) : null}
      ${list === null
        ? loadError
          ? null
          : html`<${Loading} label="Loading services" />`
        : shown.length === 0
          ? asked && !hits?.services
            ? loadError
              ? null
              : html`<${Loading} label=${`Searching ${machine.name}`} />`
            : html`
              <div class="empty" role="status">
                ${needle ? 'Nothing found.' : `${machine.name} has no services to show.`}
              </div>
            `
          : html`
              <div class="list">
                ${shown.map((svc) => {
                  const key = keyOf(svc);
                  const [main, ...rest] = (FOR_STATE[svc.state] || FOR_OTHER).filter(may);
                  const open = openKey === key;
                  const working = busy?.key === key;
                  const state = working
                    ? ACTIONS[busy.tool].doing
                    : STATE_WORDS[svc.state] || svc.state || 'Unknown';
                  // A service that describes nothing is described by its own name.
                  const description = svc.description?.replace(/\.service$/, '') === nameOf(svc) ? null : svc.description;
                  const facts = [state, description, technical || hasTwin(svc) ? svc.scope : null].filter(Boolean);
                  return html`
                    <div class="item" key=${key}>
                      <div class="row item-row">
                        <button
                          type="button"
                          class="item-open"
                          aria-expanded=${open ? 'true' : 'false'}
                          onClick=${() => setOpenKey(open ? null : key)}
                        >
                          <span class=${machine.unanswered ? 'dot off' : DOTS[svc.state] || 'dot asking'} aria-hidden="true"></span>
                          <span class="body">
                            <${FileNameSingle} className="title fn-title" name=${nameOf(svc, technical)} lines=${2} />
                            <span class="sub">${facts.join(', ')}</span>
                          </span>
                        </button>
                        ${canAct
                          ? html`
                              <span class="item-actions">
                                ${main
                                  ? html`
                                      <button
                                        type="button"
                                        class=${svc.state === 'running' ? 'btn small quiet' : 'btn small'}
                                        aria-label=${`${ACTIONS[main].label} ${spokenName(svc)}`}
                                        disabled=${Boolean(busy) && !working}
                                        aria-busy=${working ? 'true' : undefined}
                                        onClick=${() => act({ link, on, technical, tool: main, svc })}
                                      >
                                        ${ACTIONS[main].label}
                                      </button>
                                    `
                                  : null}
                                <${MoreButton}
                                  label=${`More for ${spokenName(svc)}`}
                                  onOpen=${(anchor) => setMenu({ anchor, svc, rest })}
                                />
                              </span>
                            `
                          : null}
                      </div>
                      ${failure?.key === key ? failureNotice() : null}
                      ${open
                        ? html`
                            <div class="item-more">
                              <${ServiceLog} machine=${machine} service=${svc} link=${link} reloadRef=${logReloadRef} isSilent=${Boolean(loadError) && isSilence(loadError)} />
                            </div>
                          `
                        : null}
                    </div>
                  `;
                })}
              </div>
              ${list.truncated && !needle
                ? html`<p class="section-note">The first ${all.length}. Filter to find the rest.</p>`
                : null}
            `}
      <p class="sr-only" role="status">${said}</p>
      ${menu
        ? html`
            <${Menu}
              title=${spokenName(menu.svc)}
              anchor=${menu.anchor}
              items=${[
                {
                  key: 'log',
                  label: openKey === keyOf(menu.svc) ? 'Hide log' : 'Show log',
                  onSelect: () => setOpenKey(openKey === keyOf(menu.svc) ? null : keyOf(menu.svc)),
                },
                ...menu.rest.map((tool) => ({
                  key: tool,
                  label: ACTIONS[tool].label,
                  disabled: Boolean(busy),
                  onSelect: () => act({ link, on, technical, tool, svc: menu.svc }),
                })),
              ]}
              onClose=${() => setMenu(null)}
            />
          `
        : null}
    </div>
  `;
}
