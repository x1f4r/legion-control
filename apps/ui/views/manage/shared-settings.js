// Shared settings: machines, roles, projects, favourites and paired devices that every machine
// keeps a copy of. Shows only what differs, and settles it.

import { html, useEffect, useState } from '../../vendor/preact-htm.js';
import { plainErrorMessage } from '../../lib/errors.js';
import { agreedSends, describePlan, describeRename, joinNames, planRow, planSync, readCopies, summarizeSync, syncArgs } from '../../lib/manage.js';
import { Notice, Sheet } from '../common.js';
import { Lines, Outcome } from '../connection-parts.js';
import { keepState, sayLate } from '../kept.js';
import { Gaps, Headline, Waiting } from './parts.js';

/** By machine, how it stands and what runs: `{ sum, error, said, busy }`. */
const works = keepState();
/** Counts the looks: an answer that a later one overtook is from before the last change. */
let looks = 0;

const ROW_LABELS = { send: 'Send', get: 'Get', join: 'Combine', choose: 'Choose…' };

export function SharedSettingsScreen({ link, nodeInfo, allowedSet, technical, onRequestConfirm, onRegisterRefresh, onRefreshFleet }) {
  const node = nodeInfo?.node;
  const { sum = null, error = null, said = [], busy = null } = works.use(node, (state) => Boolean(state.busy));
  const put = (change) => works.patch(node, change);
  const [choosing, setChoosing] = useState(null);

  async function look() {
    const mine = ++looks;
    const result = await link.call('fleet.sync', { direction: 'status' }, { on: node });
    const next = summarizeSync(result);
    if (mine === looks) put({ sum: next });
    return next;
  }
  /** Does `work`, which returns what its copies said, and looks again. One thing at a time. */
  async function act(id, work) {
    const { busy: before } = works.get(node);
    if (before && (before !== 'look' || id === 'look')) return;
    put({ busy: id, error: null, said: [] });
    let results = [];
    let broke = null;
    try {
      results = await work();
    } catch (err) {
      broke = err;
    }
    const why = broke || results.find((r) => r.bad)?.error;
    if (why && !works.watched(node)) sayLate('The settings were not made the same.', why);
    await look().catch((err) => {
      broke = broke || err;
    });
    // A look that was under way when something else began has nothing more to say.
    if (works.get(node).busy === id) put({ busy: null, error: broke, said: results });
    if (id !== 'look') onRefreshFleet?.();
  }
  const refresh = () => act('look', () => []);
  useEffect(() => {
    refresh();
  }, [link, node]);
  useEffect(() => onRegisterRefresh?.(refresh), [onRegisterRefresh, link, node]);

  /** Roles go first and alone: a device that comes in adds itself to them, and both copies would differ. */
  async function copy(machine, documents, move, options) {
    const said = [];
    for (const roles of [true, false]) {
      const part = documents.filter((d) => (d === 'policy.toml') === roles);
      if (part.length) said.push(...readCopies(await link.call('fleet.sync', syncArgs(machine, part, move, options), { on: node })));
    }
    return said;
  }

  /** Newer copies come here first, so what is sent on is the newest of each. */
  async function carryOut(plan) {
    const results = [];
    const gets = plan.filter((c) => c.to === sum.here);
    for (const machine of new Set(gets.flatMap((c) => c.from))) {
      results.push(...(await copy(machine, gets.filter((c) => c.from.includes(machine)).map((c) => c.document), 'get')));
    }
    if (plan.length === gets.length) return results;
    for (const { machine, documents } of agreedSends(plan, sum, await look())) {
      results.push(...(await copy(machine, documents, 'send')));
    }
    return results;
  }

  function ask(id, title, label, plan) {
    const work = () => act(id, () => carryOut(plan));
    const lines = describePlan(plan, sum);
    if (!lines.length) return work();
    return onRequestConfirm({ title, summary: html`<${Lines} of=${lines} />`, confirmLabel: label, danger: false, onConfirm: work });
  }
  function settle(machine, row) {
    const title = `${ROW_LABELS[row.move]} ${row.title.toLowerCase()}${row.move === 'send' ? ` to ${machine}` : row.move === 'get' ? ` from ${machine}` : ''}?`;
    ask(`${machine}:${row.document}`, title, ROW_LABELS[row.move], planRow(sum, machine, row));
  }
  function keep(machine, row, move) {
    setChoosing(null);
    act(`${machine}:${row.document}`, () => copy(machine, [row.document], move, { force: true }));
  }

  if (!sum && !error) return html`<div class="manage"><${Waiting}>Comparing…<//></div>`;
  const hasOpenDevices = (machine) =>
    sum.machines.some((m) => m.machine === machine && m.rows.some((r) => r.document === 'devices.toml'));
  const maySettle = allowedSet ? allowedSet.has('fleet.sync') : true;
  const open = sum ? sum.open : 0;
  const plan = sum ? planSync(sum) : [];
  const broken = sum ? sum.machines.flatMap((m) => m.rows).filter((r) => r.move === 'failed').length : 0;
  const alone = sum && sum.machines.length + sum.same.length + sum.unreachable.length === 0;

  return html`
    <div class="manage">
      <${Outcome} of=${error || said[0]}>
        ${error ? html`<${Notice} error=${error} onRetry=${refresh} />` : null}
        ${said.map(
          (r) => html`<${Notice} key=${r.title} title=${r.title} kind=${r.bad ? 'bad' : 'neutral'}
            hint=${r.error ? plainErrorMessage(r.error, '', { technical }) : r.hint} technical=${true} />`,
        )}
      <//>
      ${alone
        ? html`<div class="empty">Settings are shared once there is a second machine.</div>`
        : sum
          ? html`
              <${Headline}
                level=${open || broken ? 'warn' : 'ok'}
                busy=${busy !== null}
                action=${maySettle && plan.length > 0
                  ? html`<button type="button" class="btn primary" disabled=${busy !== null}
                      aria-busy=${busy === 'all' ? 'true' : undefined}
                      onClick=${() => ask('all', 'Make them all the same?', 'Make the same', plan)}>
                      Make the same
                    </button>`
                  : null}
              >
                ${open === 0 && broken === 0
                  ? sum.same.length === 0
                    ? 'No other machine could be compared'
                    : `${joinNames([sum.here, ...sum.same])} share the same settings`
                  : open === 1
                    ? 'One difference'
                    : open === 0
                      ? 'Some settings could not be compared'
                      : `${open} differences`}
              <//>
            `
          : null}

      ${(sum?.machines || []).map(
        ({ machine, rows }) => html`
          <section key=${machine}>
            <p class="label">${sum.here} and ${machine}</p>
            <div class="list">
              ${rows.map((row) => {
                const id = `${machine}:${row.document}`;
                const label = ROW_LABELS[row.move];
                return html`
                  <div key=${id} class="row">
                    <span class="body">
                      <span class="title">${row.title}</span>
                      <span class="sub wrap">${row.text}</span>
                    </span>
                    ${maySettle && row.move !== 'failed'
                      ? html`
                          <button type="button" class="btn small" disabled=${busy !== null}
                            aria-busy=${busy === id ? 'true' : undefined}
                            aria-label=${`${label} ${row.title}, ${machine}`}
                            onClick=${() => (row.move === 'choose' ? setChoosing({ machine, row }) : settle(machine, row))}>
                            ${label}
                          </button>
                        `
                      : null}
                  </div>
                `;
              })}
            </div>
          </section>
        `,
      )}

      ${sum
        ? html`<${Gaps} machines=${[]} reads=${new Map()}>
            ${sum.unreachable.length ? html`<p>${joinNames(sum.unreachable)} ${sum.unreachable.length === 1 ? 'is' : 'are'} off.</p>` : null}
            ${sum.oddNames.map((line) => html`<p key=${line}>${line}</p>`)}
            ${sum.same.length && open + broken > 0 ? html`<p>${joinNames(sum.same)} ${sum.same.length === 1 ? 'has' : 'have'} the same settings as ${sum.here}.</p>` : null}
          <//>`
        : null}

      ${choosing
        ? html`
            <${Sheet} title=${`Which ${choosing.row.title.toLowerCase()}?`} onClose=${() => setChoosing(null)} className="manage-sheet">
              <p>
                Changed on ${sum.here} and on ${choosing.machine}. The other copy is replaced and kept as a backup.
                ${choosing.row.document === 'policy.toml' ? ' Both then follow the roles you keep.' : ''}
                ${choosing.row.document === 'policy.toml' && hasOpenDevices(choosing.machine) ? ' A device that only the other one knows loses its access there until you share the paired devices.' : ''}
                ${sum.renames[choosing.machine] ? ` If you keep ${sum.here}, ${describeRename(sum.renames[choosing.machine], choosing.machine)}` : ''}
              </p>
              <div class="actions">
                ${[['send', sum.here], ['get', choosing.machine]].map(
                  ([move, from]) => html`
                    <button key=${move} type="button" class="btn" onClick=${() => keep(choosing.machine, choosing.row, move)}>Keep ${from}</button>
                  `,
                )}
              </div>
            <//>
          `
        : null}
    </div>
  `;
}
