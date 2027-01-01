// History: what was done on the machines, by whom, and what failed.

import { html, useMemo, useState } from '../../vendor/preact-htm.js';
import { describeCaller, groupByDay, mergeHistory, timeOfDay } from '../../lib/manage.js';
import { formatDurationMs } from '../../lib/format.js';
import { Gaps, useFleetRead, Waiting } from './parts.js';

const SHOWS = [
  { value: 'changes', label: 'Changes' },
  { value: 'failed', label: 'Failed' },
  { value: 'all', label: 'Everything' },
];
const DEPTH = 500;
const PAGE = 60;

export function HistoryScreen({ item = null, capsStore, snapshot, tools, technical, onRegisterRefresh }) {
  const all = snapshot?.machines || [];
  const [machine, setMachine] = useState(item || '');
  const [show, setShow] = useState('changes');
  const [limit, setLimit] = useState(PAGE);
  const [open, setOpen] = useState(null);
  const { reads, reload, waiting, pending } = useFleetRead({
    capsStore,
    machines: all,
    tool: 'audit.tail',
    args: { limit: DEPTH },
    onRegisterRefresh,
  });
  const effects = useMemo(() => new Map((tools || []).map((t) => [t.name, t.effect])), [tools]);
  const rows = useMemo(
    () =>
      mergeHistory(
        [...reads].filter(([name]) => !machine || name === machine).map(([name, read]) => [name, read.value?.entries]),
        { show, effects, limit: limit + 1 },
      ),
    [reads, machine, show, effects, limit],
  );

  if (waiting) return html`<div class="manage"><${Waiting} rows=${5}>Reading the history…<//></div>`;

  const many = reads.size > 1;
  return html`
    <div class="manage">
      <div class="manage-filter">
        <div class="seg" role="group" aria-label="Show">
          ${SHOWS.map(
            (o) => html`<button key=${o.value} type="button" aria-pressed=${String(show === o.value)}
              onClick=${() => {
                setShow(o.value);
                setLimit(PAGE);
              }}>${o.label}</button>`,
          )}
        </div>
        ${many || machine
          ? html`<select class="input plain" aria-label="Machine" value=${machine} onChange=${(e) => setMachine(e.currentTarget.value)}>
              <option value="">Every machine</option>
              ${[...new Set([...reads.keys(), machine].filter(Boolean))].map((name) => html`<option key=${name} value=${name}>${name}</option>`)}
            </select>`
          : null}
      </div>
      ${groupByDay(rows.slice(0, limit)).map(
        (group) => html`
          <section key=${group.day}>
            <p class="label">${group.label}</p>
            <div class="list">
              ${group.rows.map(
                (row) => html`<${HistoryRow} key=${row.id} row=${row} where=${many && !machine} technical=${technical}
                  open=${open === row.id} onToggle=${() => setOpen(open === row.id ? null : row.id)} />`,
              )}
            </div>
          </section>
        `,
      )}
      ${rows.length === 0 && [...reads.values()].some((r) => r.value)
        ? html`<div class="empty">${show === 'failed' ? 'Nothing failed lately.' : 'Nothing was changed lately.'}</div>`
        : null}
      ${rows.length > limit
        ? html`<div class="manage-actions centred"><button type="button" class="btn" onClick=${() => setLimit(limit + PAGE)}>Show more</button></div>`
        : null}
      <${Gaps} machines=${machine ? all.filter((m) => m.name === machine) : all} reads=${reads} pending=${pending} onRetry=${reload} />
    </div>
  `;
}

function HistoryRow({ row, where, open, technical, onToggle }) {
  const entry = row.entries[0];
  return html`
    <div class=${open ? 'manage-entry open' : 'manage-entry'}>
      <button type="button" class="row" aria-expanded=${String(open)} onClick=${onToggle}>
        <span class="body">
          <span class="title">${technical ? entry.tool : row.title}${row.count > 1 ? html` <span class="manage-count">${row.count} times</span>` : null}</span>
          <span class="sub">${row.who}${where ? ` on ${row.machine}` : ''}${row.object ? html`, <bdi>${row.object}</bdi>` : null}</span>
        </span>
        ${row.failed ? html`<span class="state failed">${entry.outcome === 'denied' ? 'Not allowed' : 'Failed'}</span>` : null}
        <time class="manage-time" datetime=${entry.time}>${timeOfDay(row.at)}</time>
      </button>
      ${open ? html`<${EntryDetail} entry=${entry} />` : null}
    </div>
  `;
}

const DOORS = { cli: 'Command line', ssh: 'App over SSH', http: 'Browser', mcp: 'AI agent', rpc: 'Another machine', stream: 'File transfer' };

function EntryDetail({ entry }) {
  const args = entry.args && typeof entry.args === 'object' ? Object.entries(entry.args) : [];
  const message = typeof entry.message === 'string' ? entry.message : null;
  return html`
    <dl class="manage-facts">
      ${message ? html`<div><dt>Why</dt><dd>${message}</dd></div>` : null}
      <div><dt>By</dt><dd>${describeCaller(entry)}${DOORS[entry.door] ? `, ${DOORS[entry.door].toLowerCase()}` : ''}</dd></div>
      <div><dt>When</dt><dd>${new Date(entry.time).toLocaleString()}${entry.duration >= 1 ? `, took ${formatDurationMs(entry.duration * 1000)}` : ''}</dd></div>
      <div><dt>Tool</dt><dd class="mono">${entry.tool}</dd></div>
      ${args.map(
        ([key, value]) => html`<div key=${key}><dt>${key.charAt(0).toUpperCase() + key.slice(1).replace(/_/g, ' ')}</dt><dd class="mono">${typeof value === 'string' ? value : JSON.stringify(value)}</dd></div>`,
      )}
    </dl>
  `;
}
