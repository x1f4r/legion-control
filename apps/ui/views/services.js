// The Services section: what runs in the background on a machine, and its log.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Loading, Notice, UnreadNotice } from './common.js';
import { sayLate } from './kept.js';
import { Menu, MoreButton } from './menu.js';

const FILTER_FROM = 9;
const FILTER_WAIT_MS = 200;
const LIST_LIMIT = 200;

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
/** The log open on each machine: a phone that is turned builds this screen anew. */
const openLogs = new Map();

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

function ServiceLog({ machine, service, link, reloadRef }) {
  const [log, setLog] = useState(null);
  const [error, setError] = useState(null);

  useEffect(() => {
    let alive = true;
    async function load() {
      try {
        const res = await link.call(
          'svc.logs',
          { name: service.name, scope: service.scope, lines: 50 },
          { on: machine.name },
        );
        if (!alive) return;
        setLog(res);
        setError(null);
      } catch (err) {
        if (alive) setError(err);
      }
    }
    reloadRef.current = load;
    load();
    return () => {
      alive = false;
      if (reloadRef.current === load) reloadRef.current = null;
    };
  }, [machine.name, service.name, service.scope, service.state]);

  if (error) return html`<${Notice} error=${error} />`;
  if (!log) return html`<p class="late" role="status">Loading the log</p>`;
  if (!log.lines?.length) return html`<p class="dim">The log is empty.</p>`;
  return html`<pre class="out wrap" aria-label=${`Log of ${service.name}`}>${log.lines.join('\n')}</pre>`;
}

export function ServicesTab({ machine, link, allowedSet, technical, onRegisterRefresh = null }) {
  const [list, setList] = useState(() => seen.get(machine.name) || null);
  const [answer, setAnswer] = useState(null); // what a search brought: { needle, services } or { needle, error }
  const [filter, setFilter] = useState('');
  const [openKey, showLog] = useState(openLogs.get(machine.name) || null);
  const setOpenKey = (key) => {
    openLogs.set(machine.name, key);
    showLog(key);
  };
  const [busy, setBusy] = useState(null);
  // Apart from each other: a list that loaded says nothing about the action that failed on a row.
  const [failure, setFailure] = useState(null);
  const [listError, setListError] = useState(null);
  const [menu, setMenu] = useState(null);
  const logReloadRef = useRef(null);
  const aliveRef = useRef(true);
  const on = machine.name;
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);
  const canAct = Object.keys(ACTIONS).some(may);
  const needle = filter.trim().toLowerCase();

  async function load() {
    try {
      const res = await link.call('svc.list', { limit: LIST_LIMIT }, { on });
      const services = Array.isArray(res?.services) ? res.services : [];
      const next = {
        services: orderServices(services, seen.get(on)?.services),
        truncated: Boolean(res?.truncated),
      };
      seen.set(on, next);
      if (!aliveRef.current) return;
      setList(next);
      setListError(null);
    } catch (err) {
      if (aliveRef.current) setListError(err);
    }
  }

  useEffect(() => {
    aliveRef.current = true;
    load();
    return () => {
      aliveRef.current = false;
    };
  }, [on]);

  // The list holds the first services only. Past that, the machine does the searching, again each
  // time the list was read.
  useEffect(() => {
    if (!needle || !list?.truncated) return undefined;
    let alive = true;
    const timer = window.setTimeout(() => {
      link
        .call('svc.list', { limit: LIST_LIMIT, filter: needle }, { on })
        .then((res) => ({ needle, services: Array.isArray(res?.services) ? res.services : [] }))
        .catch((error) => ({ needle, error }))
        .then((next) => {
          if (alive) setAnswer(next);
        });
    }, FILTER_WAIT_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [needle, on, list]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => Promise.all([load(), logReloadRef.current?.()]));
  }, [onRegisterRefresh, on]);

  async function act(tool, svc) {
    if (busy) return;
    const key = keyOf(svc);
    setBusy({ key, tool });
    setFailure(null);
    try {
      const updated = await link.call(tool, { name: svc.name, scope: svc.scope }, { on });
      const merge = (s) => (keyOf(s) === key ? { ...s, state: updated?.state || s.state } : s);
      setList((prev) => (prev ? { ...prev, services: prev.services.map(merge) } : prev));
      setAnswer((prev) => (prev?.services ? { ...prev, services: prev.services.map(merge) } : prev));
      await load();
    } catch (error) {
      if (aliveRef.current) setFailure({ key, error });
      else sayLate(`Could not ${ACTIONS[tool].label.toLowerCase()} ${nameOf(svc)} on ${on}.`, error);
      // A restart that failed can leave it stopped.
      await load();
    } finally {
      setBusy(null);
    }
  }

  const all = list?.services || [];
  const asked = needle && list?.truncated;
  const hits = asked && answer?.needle === needle ? answer : null;
  const shown = !needle
    ? all
    : hits?.services || all.filter((s) => `${s.name} ${s.description || ''}`.toLowerCase().includes(needle));

  const loadError = listError || hits?.error;

  // Every row here is a service; only who reads unit names needs the ending.
  const nameOf = (svc) => (technical ? svc.name : svc.name.replace(/\.service$/, ''));

  return html`
    <div class="section">
      ${all.length >= FILTER_FROM
        ? html`
            <input
              class="input plain section-filter"
              data-typed
              type="search"
              value=${filter}
              onInput=${(e) => setFilter(e.target.value)}
              placeholder="Filter services"
              aria-label="Filter services"
            />
          `
        : null}
      ${loadError ? html`<${UnreadNotice} error=${loadError} onRetry=${load} />` : null}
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
                  const facts = [state, svc.description, technical ? svc.scope : null].filter(Boolean);
                  return html`
                    <div class="item" key=${key}>
                      <div class="row item-row">
                        <button
                          type="button"
                          class="item-open"
                          aria-expanded=${open ? 'true' : 'false'}
                          onClick=${() => setOpenKey(open ? null : key)}
                        >
                          <span class=${DOTS[svc.state] || 'dot asking'} aria-hidden="true"></span>
                          <span class="body">
                            <span class="title">${nameOf(svc)}</span>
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
                                        aria-label=${`${ACTIONS[main].label} ${nameOf(svc)}`}
                                        disabled=${Boolean(busy) && !working}
                                        aria-busy=${working ? 'true' : undefined}
                                        onClick=${() => act(main, svc)}
                                      >
                                        ${ACTIONS[main].label}
                                      </button>
                                    `
                                  : null}
                                <${MoreButton}
                                  label=${`More for ${nameOf(svc)}`}
                                  onOpen=${(anchor) => setMenu({ anchor, svc, rest })}
                                />
                              </span>
                            `
                          : null}
                      </div>
                      ${failure?.key === key ? html`<${Notice} error=${failure.error} onDismiss=${() => setFailure(null)} />` : null}
                      ${open
                        ? html`
                            <div class="item-more">
                              <${ServiceLog} machine=${machine} service=${svc} link=${link} reloadRef=${logReloadRef} />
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
      ${menu
        ? html`
            <${Menu}
              title=${nameOf(menu.svc)}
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
                  onSelect: () => act(tool, menu.svc),
                })),
              ]}
              onClose=${() => setMenu(null)}
            />
          `
        : null}
    </div>
  `;
}
