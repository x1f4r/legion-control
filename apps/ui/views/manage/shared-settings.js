// Shared settings: machines, roles, projects, favourites and paired devices that every machine
// keeps a copy of. Shows only what differs, and settles it.

import { html, useEffect, useState } from '../../vendor/preact-htm.js';
import { awayReasons, machineStanding } from '../../lib/activity.js';
import { plainErrorMessage } from '../../lib/errors.js';
import { agreedSends, describePlan, describeRename, failedCopy, joinNames, planRow, planSync, readCopies, readFrom, settleCopies, summarizeSync, syncArgs } from '../../lib/manage.js';
import { shortName } from '../../lib/format.js';
import { Notice, Sheet, UnreadNotice } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { Lines, Outcome } from '../connection-parts.js';
import { keepState, readAgain, say } from '../kept.js';
import { Gaps, Headline, Waiting } from './parts.js';

/** By machine, how it stands and what runs: `{ sum, error, said, busy }`. */
const works = keepState();
/** How long a copy may take. */
const COPY_MS = 120_000;
/** Counts the looks: an answer that a later one overtook is from before the last change. */
let looks = 0;

const ROW_LABELS = { send: 'Send', get: 'Get', join: 'Combine', choose: 'Choose…' };

export function SharedSettingsScreen({ link, nodeInfo, snapshot, allowedSet, technical, onRequestConfirm, onRegisterRefresh, onRefreshFleet }) {
  const node = nodeInfo?.node;
  const { sum = null, error = null, said = [], busy = null } = works.use(node, (state) => Boolean(state.busy));
  const put = (change) => works.patch(node, change);
  const [choosing, setChoosing] = useState(null);

  async function look() {
    const mine = ++looks;
    const result = await readFrom(link, node, 'fleet.sync', { direction: 'status' });
    const next = summarizeSync(result);
    if (mine === looks) put({ sum: next });
    return next;
  }
  /** Does `work`, which puts what its copies say in the list it gets, and looks again. One thing at a time. */
  async function act(id, work) {
    const { busy: before } = works.get(node);
    if (before && (before !== 'look' || id === 'look')) return;
    // What could not be compared is said until it was, not taken away by every new try.
    put(id === 'look' && !works.get(node).sum ? { busy: id } : { busy: id, error: null, said: [] });
    const copies = [];
    let broke = null;
    try {
      await work(copies);
    } catch (err) {
      broke = err;
    }
    const now = await look().catch((err) => {
      broke = broke || err;
      return null;
    });
    const results = settleCopies(copies, now);
    const why = broke || results.find((r) => r.bad)?.error;
    if (why && id !== 'look' && !works.watched(node)) say(now ? 'The settings were not made the same.' : 'It is not known whether the settings are the same now.', why);
    // A look that was under way when something else began has nothing more to say.
    // Without a fresh comparison nobody knows how things stand, so the last one is not shown either.
    if (works.get(node).busy === id) put({ busy: null, error: broke, said: results, ...(now ? {} : { sum: null }) });
    if (id !== 'look') onRefreshFleet?.();
  }
  const refresh = () => act('look', () => {});
  useEffect(() => {
    refresh();
  }, [link, node]);
  // As the last comparison has it: what was settled meanwhile is no choice any more.
  const choice = sum?.machines
    .flatMap(({ machine, rows }) => rows.map((row) => ({ machine, row })))
    .find(({ machine, row }) => `${machine}:${row.document}` === choosing && row.move === 'choose');
  useEffect(() => {
    if (!choice) setChoosing(null);
  }, [!choice]);
  useEffect(() => onRegisterRefresh?.(refresh), [onRegisterRefresh, link, node]);

  /** One copy. Without an answer nobody knows, so every document counts as not copied until the next look. */
  async function copy(copies, machine, documents, move, options) {
    if (!documents.length) return;
    try {
      copies.push(...readCopies(await readFrom(link, node, 'fleet.sync', syncArgs(machine, documents, move, options), { ms: COPY_MS })));
    } catch (error) {
      const [from, on] = move === 'get' ? [machine, sum.here] : [sum.here, machine];
      copies.push(...documents.map((document) => failedCopy(document, from, on, error)));
    } finally {
      readAgain(move === 'get' ? node : machine);
    }
  }

  /**
   * Roles go before all else: a device that comes in adds itself to them, and both copies would differ.
   * Where the roles did not get through, no device is let in under the old ones.
   */
  async function copyAll(copies, steps, move) {
    for (const { machine, documents } of steps) await copy(copies, machine, documents.filter((d) => d === 'policy.toml'), move);
    for (const { machine, documents } of steps) {
      const [from, on] = move === 'get' ? [machine, sum.here] : [sum.here, machine];
      const isHeld = (d) => d === 'devices.toml' && copies.some((c) => c.document === 'policy.toml' && c.on.includes(on));
      await copy(copies, machine, documents.filter((d) => d !== 'policy.toml' && !isHeld(d)), move);
      copies.push(...documents.filter(isHeld).map((d) => failedCopy(d, from, on, { code: 'failed', message: 'The roles have to be there first.' })));
    }
  }

  /** Newer copies come here first, so what is sent on is the newest of each. */
  async function carryOut(plan, copies) {
    const gets = plan.filter((c) => c.to === sum.here);
    const sources = [...new Set(gets.flatMap((c) => c.from))];
    await copyAll(copies, sources.map((machine) => ({ machine, documents: gets.filter((c) => c.from.includes(machine)).map((c) => c.document) })), 'get');
    if (plan.length > gets.length) await copyAll(copies, agreedSends(plan, sum, await look(), copies), 'send');
  }

  function ask(id, title, label, plan) {
    // The question goes once all is copied. The look after that shows on the screen.
    const work = () =>
      new Promise((done) => {
        act(id, (copies) => carryOut(plan, copies).finally(done)).finally(done);
      });
    const lines = describePlan(plan, sum);
    if (!lines.length) return work();
    return onRequestConfirm({ title, doing: 'Sharing settings', summary: html`<${Lines} of=${lines} />`, confirmLabel: label, danger: false, onConfirm: work });
  }
  function settle(machine, row) {
    const other = shortName(machine);
    const title = `${ROW_LABELS[row.move]} ${shortName(row.title.toLowerCase())}${row.move === 'send' ? ` to ${other}` : row.move === 'get' ? ` from ${other}` : ''}?`;
    ask(`${machine}:${row.document}`, title, ROW_LABELS[row.move], planRow(sum, machine, row));
  }
  function keep({ machine, row }, move) {
    setChoosing(null);
    act(`${machine}:${row.document}`, (copies) => copy(copies, machine, [row.document], move, { force: true }));
  }

  if (!sum && !error) return html`<div class="manage"><${Waiting}>Comparing…<//></div>`;
  const hasOpenDevices = (machine) =>
    sum.machines.some((m) => m.machine === machine && m.rows.some((r) => r.document === 'devices.toml'));
  const maySettle = allowedSet ? allowedSet.has('fleet.sync') : true;
  const open = sum ? sum.open : 0;
  const plan = sum ? planSync(sum) : [];
  const broken = sum ? sum.machines.flatMap((m) => m.rows).filter((r) => r.move === 'failed').length : 0;
  // Not every machine that was not reached is off.
  const away = sum
    ? sum.unreachable.filter((m) => !sum.slow.includes(m)).map((name) => {
        const seen = snapshot?.machines?.find((m) => m.name === name);
        return ['off', 'refused'].includes(seen && machineStanding(seen)) ? seen : { name, unanswered: true };
      })
    : [];
  const alone = sum && sum.machines.length + sum.same.length + sum.unreachable.length === 0;

  return html`
    <div class="manage">
      <${Outcome} of=${error || said[0]}>
        ${!error
          ? null
          : sum
            ? html`<${Notice} error=${error} onRetry=${refresh} />`
            : html`<${UnreadNotice} error=${error} onRetry=${refresh} alone=${true} />`}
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
            <h2 class="label">${joinNames([sum.here, machine])}</h2>
            <div class="list">
              ${rows.map((row) => {
                const id = `${machine}:${row.document}`;
                const label = ROW_LABELS[row.move];
                return html`
                  <div key=${id} class="row">
                    <span class="body">
                      <${FileNameSingle} className="title fn-title" name=${row.title} lines=${2} />
                      <span class="sub wrap">${row.text}</span>
                    </span>
                    ${maySettle && row.move !== 'failed'
                      ? html`
                          <button type="button" class="btn small" disabled=${busy !== null}
                            aria-busy=${busy === id ? 'true' : undefined}
                            aria-label=${`${label} ${row.title}, ${machine}`}
                            onClick=${() => (row.move === 'choose' ? setChoosing(id) : settle(machine, row))}>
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
            ${awayReasons(away).map((reason) => html`<p key=${reason}>${reason}.</p>`)}
            ${sum.slow.length ? html`<p>${joinNames(sum.slow)} did not answer in time.</p>` : null}
            ${sum.oddNames.map((line) => html`<p key=${line}>${line}</p>`)}
            ${sum.same.length && open + broken > 0 ? html`<p>${joinNames(sum.same)} ${sum.same.length === 1 ? 'has' : 'have'} the same settings as ${shortName(sum.here)}.</p>` : null}
          <//>`
        : null}

      ${choice
        ? html`
            <${Sheet} title=${`Which ${choice.row.title.toLowerCase()}?`} onClose=${() => setChoosing(null)} className="manage-sheet">
              <p>
                Changed on ${shortName(sum.here)} and on ${shortName(choice.machine)}. The other copy is replaced and kept as a backup.
                ${choice.row.document === 'policy.toml' ? ' Both then follow the roles you keep.' : ''}
                ${choice.row.document === 'policy.toml' && hasOpenDevices(choice.machine) ? ' A device that only the other one knows loses its access there until you share the paired devices.' : ''}
                ${sum.renames[choice.machine] ? ` If you keep ${shortName(sum.here)}, ${describeRename(sum.renames[choice.machine], choice.machine)}` : ''}
              </p>
              <div class="actions">
                ${[['send', sum.here], ['get', choice.machine]].map(
                  ([move, from]) => html`
                    <button key=${move} type="button" class="btn" disabled=${busy !== null && busy !== 'look'} onClick=${() => keep(choice, move)}><span>Keep ${shortName(from)}</span></button>
                  `,
                )}
              </div>
            <//>
          `
        : null}
    </div>
  `;
}
