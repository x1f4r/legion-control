// Shared settings: machines, roles, projects, favourites and paired devices that every machine
// keeps a copy of. Shows only what differs, and settles it.

import { html, useEffect, useState } from '../../vendor/preact-htm.js';
import { plainErrorMessage } from '../../lib/errors.js';
import { documentTitle, joinNames, summarizeSync, syncArgs, syncConsequence, syncFailures } from '../../lib/manage.js';
import { Notice, Sheet } from '../common.js';
import { Outcome } from '../connection-parts.js';
import { keepState, sayLate } from '../kept.js';
import { Gaps, Headline, Waiting } from './parts.js';

/** By machine, how it stands and what runs: `{ sum, error, failures, busy }`. */
const works = keepState();
/** Counts the looks: an answer that a later one overtook is from before the last change. */
let looks = 0;

export function SharedSettingsScreen({ link, nodeInfo, allowedSet, technical, onRequestConfirm, onRegisterRefresh, onRefreshFleet }) {
  const node = nodeInfo?.node;
  const { sum = null, error = null, failures = [], busy = null } = works.use(node, (state) => Boolean(state.busy));
  const put = (change) => works.patch(node, change);
  const [choosing, setChoosing] = useState(null);

  async function look() {
    const mine = ++looks;
    const result = await link.call('fleet.sync', { direction: 'status' }, { on: node });
    const next = summarizeSync(result);
    if (mine === looks) put({ sum: next });
    return next;
  }
  /** Does `work`, which returns the copies that failed, and looks again. One thing at a time. */
  async function act(id, work) {
    const { busy: before } = works.get(node);
    if (before && (before !== 'look' || id === 'look')) return;
    put({ busy: id, error: null, failures: [] });
    let failed = [];
    let broke = null;
    try {
      failed = await work();
    } catch (err) {
      broke = err;
    }
    const why = broke || failed[0]?.error;
    if (why && !works.watched(node)) sayLate('The settings were not made the same.', why);
    await look().catch((err) => {
      broke = broke || err;
    });
    // A look that was under way when something else began has nothing more to say.
    if (works.get(node).busy === id) put({ busy: null, error: broke, failures: failed });
    if (id !== 'look') onRefreshFleet?.();
  }
  const refresh = () => act('look', () => []);
  useEffect(() => {
    refresh();
  }, [link, node]);
  useEffect(() => onRegisterRefresh?.(refresh), [onRegisterRefresh, link, node]);

  async function copy(machine, documents, move, options) {
    return syncFailures(await link.call('fleet.sync', syncArgs(machine, documents, move, options), { on: node }));
  }

  // Newer copies come here first, so what is sent on afterwards is the newest of each.
  async function settleAll() {
    const failed = [];
    for (const { machine, rows } of sum.machines) {
      const documents = rows.filter((r) => r.move === 'get').map((r) => r.document);
      if (documents.length) failed.push(...(await copy(machine, documents, 'get')));
    }
    for (const { machine, rows } of (await look()).machines) {
      const documents = rows.filter((r) => r.move === 'send').map((r) => r.document);
      if (documents.length) failed.push(...(await copy(machine, documents, 'send')));
    }
    return failed;
  }

  function ask(title, consequences, label, work) {
    const summary = [...new Set(consequences.filter(Boolean))].join(' ');
    if (!summary) return work();
    return onRequestConfirm({ title, summary, confirmLabel: label, danger: false, onConfirm: work });
  }

  function onSettleAll() {
    const consequences = sum.machines.flatMap(({ machine, rows }) => [
      syncConsequence(rows.filter((r) => r.move === 'get').map((r) => r.document), machine, sum.here),
      syncConsequence(rows.filter((r) => r.move === 'send').map((r) => r.document), sum.here, machine),
    ]);
    ask('Make them all the same?', consequences, 'Make the same', () => act('all', settleAll));
  }

  function settleOne(machine, row, move, options) {
    return act(`${machine}:${row.document}`, () => copy(machine, [row.document], move, options));
  }
  function settle(machine, row, move) {
    const [from, to] = move === 'get' ? [machine, sum.here] : [sum.here, machine];
    ask(`${row.title}: use the copy on ${from}?`, [syncConsequence([row.document], from, to)], 'Use this copy', () => settleOne(machine, row, move));
  }

  if (!sum && !error) return html`<div class="manage"><${Waiting}>Comparing…<//></div>`;
  const maySettle = allowedSet ? allowedSet.has('fleet.sync') : true;
  const open = sum ? sum.movable + sum.undecided : 0;
  const broken = sum ? sum.machines.flatMap((m) => m.rows).filter((r) => r.move === 'failed').length : 0;
  const alone = sum && sum.machines.length + sum.same.length + sum.unreachable.length === 0;

  return html`
    <div class="manage">
      <${Outcome} of=${error || failures[0]}>
        ${error ? html`<${Notice} error=${error} onRetry=${refresh} />` : null}
        ${failures.map(
          (f) => html`<${Notice} key=${`${f.machine}:${f.document}`}
            title=${`${documentTitle(f.document)} on ${f.machine} stayed as it was`} hint=${plainErrorMessage(f.error, '', { technical })} technical=${true} />`,
        )}
      <//>
      ${alone
        ? html`<div class="empty">Settings are shared once there is a second machine.</div>`
        : sum
          ? html`
              <${Headline}
                level=${open || broken ? 'warn' : 'ok'}
                busy=${busy !== null}
                action=${maySettle && sum.movable > 0
                  ? html`<button type="button" class="btn primary" disabled=${busy !== null}
                      aria-busy=${busy === 'all' ? 'true' : undefined} onClick=${onSettleAll}>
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
                const label = row.move === 'send' ? 'Send' : row.move === 'get' ? 'Get' : 'Choose…';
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
                            onClick=${() => (row.move === 'choose' ? setChoosing({ machine, row }) : settle(machine, row, row.move))}>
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
            ${sum.same.length && open + broken > 0 ? html`<p>${joinNames(sum.same)} ${sum.same.length === 1 ? 'has' : 'have'} the same settings as ${sum.here}.</p>` : null}
          <//>`
        : null}

      ${choosing
        ? html`
            <${Sheet} title=${`Which ${choosing.row.title.toLowerCase()}?`} onClose=${() => setChoosing(null)} className="manage-sheet">
              <p>Changed on ${sum.here} and on ${choosing.machine}. The other copy is replaced and kept as a backup.${choosing.row.document === 'devices.toml' ? ' Every device in the copy you keep gets into both.' : ''}</p>
              <div class="actions">
                ${[['send', sum.here], ['get', choosing.machine]].map(
                  ([move, from]) => html`
                    <button key=${move} type="button" class="btn" onClick=${() => {
                      setChoosing(null);
                      settleOne(choosing.machine, choosing.row, move, { force: true });
                    }}>Keep ${from}</button>
                  `,
                )}
              </div>
            <//>
          `
        : null}
    </div>
  `;
}
