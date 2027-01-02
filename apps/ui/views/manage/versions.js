// Update your machines: which version every machine runs, and bringing them all to the newest.

import { html, useEffect, useState } from '../../vendor/preact-htm.js';
import { describeUpdate, isTooOld, joinNames, LONG_MS, makeSure, readFrom, summarizeVersions, unexplainedFailures } from '../../lib/manage.js';
import { MachineName, Notice, UnreadNotice } from '../common.js';
import { Outcome } from '../connection-parts.js';
import { keepState, readAgain, sayLate } from '../kept.js';
import { Failure, Gaps, Headline, mayUse, useFleetRead, Waiting } from './parts.js';

/** The updates this app has started: `{ runs: { [machine]: { state, version, note, error } }, all, last }`. `last` is the machine updated last. */
const updates = keepState();
const HERE = 'versions';
const isUpdating = ({ runs = {}, all = false }) => all || Object.values(runs).some((r) => r.state === 'busy');

/** `{ runs, all, last, updating }`: shared by every screen that offers an update, so none runs twice. */
export function useUpdates() {
  const { runs = {}, all = false, last = null } = updates.use(HERE, isUpdating);
  return { runs, all, last, updating: isUpdating({ runs, all }) };
}

/** `next` is the release to come, and `before` what runs there now, where that is known. */
export async function update({ link, capsStore }, machine, next, before = null) {
  const put = (run) => updates.patch(HERE, { runs: { ...updates.get(HERE).runs, [machine]: run } });
  put({ state: 'busy' });
  try {
    const result = await makeSure(machine, () => link.call('meta.update', {}, { on: machine }), async (error) => {
      const { version } = await readFrom(link, machine, 'meta.version');
      if (version === next || (before && version !== before)) return { installed_version: version };
      // What runs there can still be the old one. Only a download that took too long changed nothing.
      if (error.code !== 'timeout' || error.silent) throw version;
      return false;
    }, LONG_MS);
    put({ state: 'done', version: result?.installed_version, note: result?.note });
    updates.patch(HERE, { last: machine });
    capsStore.invalidate(machine);
  } catch (error) {
    put({ state: 'failed', error });
    if (!updates.watched(HERE)) sayLate(`Updating ${machine}`, error);
  }
  // The next machine does not wait for this.
  readAgain(machine);
}

export function VersionsScreen(props) {
  const { capsStore, snapshot, nodeInfo, technical, onRegisterRefresh, onRefreshFleet } = props;
  const machines = snapshot?.machines || [];
  const versions = useFleetRead({ capsStore, machines, tool: 'meta.version' });
  const checks = useFleetRead({ capsStore, machines, tool: 'meta.update', args: { dry_run: true } });
  const { runs, all, last, updating } = useUpdates();
  const [before] = useState(runs);
  useEffect(() => {
    const off = onRegisterRefresh?.(() => Promise.all([versions.reload(), checks.reload()]));
    return off;
  }, [onRegisterRefresh, versions.reload, checks.reload]);

  if (versions.waiting) return html`<div class="manage"><${Waiting}>Asking each machine…<//></div>`;

  const answered = [...versions.reads].filter(([machine, read]) => read.value || runs[machine]);
  const rows = answered.map(([machine, read]) => {
    const check = checks.reads.get(machine);
    // What could be updated at an earlier visit says nothing about now.
    const isAsked = !check?.isNow && !check?.error;
    return { machine, build: read.value?.build, run: runs[machine], isAsked, ...describeUpdate(read.value, check?.value, check?.error) };
  });
  const ready = rows.filter((r) => r.state === 'new' && mayUse(props, r.machine, 'meta.update') && r.run?.state !== 'done');
  const newest = rows.find((r) => r.next)?.next;
  const unread = new Map(rows.filter((r) => r.problem && !r.run && !isTooOld(r.problem)).map((r) => [r.machine, { error: r.problem }]));
  // What ended elsewhere was said there.
  const updated = rows.find((r) => r.machine === last && r.run?.state === 'done' && r.run !== before[last]);
  const checking = rows.some((r) => r.state === 'checking');
  // Until every machine has said whether there is something for it, "all" would leave some out.
  const asking = versions.pending.length > 0 || rows.some((r) => r.isAsked);
  // A failed update is said at its machine, or below when that one is not on the list.
  const unsaid = Object.entries(runs).filter(([m, { error }]) => error && !rows.some((r) => r.machine === m));

  // One after the other, and last the machine every other one is reached through.
  async function updateAll() {
    updates.patch(HERE, { all: true });
    const isNode = (r) => Number(r.machine === nodeInfo?.node);
    for (const r of [...ready].sort((a, b) => isNode(a) - isNode(b))) await update(props, r.machine, r.next, r.current);
    updates.patch(HERE, { all: false });
    onRefreshFleet?.();
  }

  return html`
    <div class="manage">
      ${rows.length > 0
        ? html`
            <${Headline}
              busy=${asking}
              action=${ready.length > 1 || all
                ? html`
                    <button type="button" class="btn primary waits" disabled=${updating || asking}
                      aria-busy=${all ? 'true' : undefined} onClick=${updateAll}>
                      Update all
                    </button>
                  `
                : null}
            >
              ${summarizeVersions(rows, ready.length > 0 ? newest : null, rows.length === machines.length)}
            <//>
          `
        : null}
      <div class="list">
        ${rows.map((row) => html`<${VersionRow} key=${row.machine} row=${row} technical=${technical}
          can=${mayUse(props, row.machine, 'meta.update')} locked=${updating} only=${ready.length === 1} told=${ready.length === 0}
          onUpdate=${async () => {
            await update(props, row.machine, row.next, row.current);
            onRefreshFleet?.();
          }} />`)}
      </div>
      <${Outcome} of=${unsaid[0]?.[1].error}>
        ${unsaid.map(([m, { error }]) => html`<${Failure} key=${m} title=${`${m} was not updated.`} error=${error} technical=${technical} />`)}
      <//>
      <p class="sr-only" role="status">${updated ? `${last}: ${updatedTo(updated)}` : ''}</p>
      ${unexplainedFailures(machines, unread).map(
        // Every look asks the release server, which allows a few an hour: again only when someone wants it.
        // Where nothing else is going on, the headline says already what did not work.
        ({ machines: names, error }) => html`<${UnreadNotice} key=${names.join()} kind="neutral" error=${{ ...error, machine: joinNames(names) }}
          title=${ready.length || checking ? `Could not look for a newer Legion on ${joinNames(names)}.` : null}
          onRetry=${() => checks.reload(names)} onAsk=${() => {}} />`,
      )}
      <${Gaps} machines=${machines} reads=${versions.reads} pending=${versions.pending} onRetry=${versions.reload} />
    </div>
  `;
}

const updatedTo = ({ run, next }) => (run.version || next ? `Updated to ${run.version || next}` : 'Updated');

/** `told`: the headline says already that machines are still checked. */
function VersionRow({ row, can, locked, only, told, technical, onUpdate }) {
  const { machine, state, current, next, run } = row;
  const line =
    run?.state === 'done'
      ? updatedTo(row)
      : run?.state === 'busy'
        ? next ? `Updating to ${next}…` : 'Updating…'
        : state === 'package'
            ? `${current}, updated by ${row.manager}`
            : state === 'checking' && !told
              ? `${current}, checking…`
              : html`${current}${state === 'new' && row.isAsked ? html`<span class="late">, checking…</span>` : null}`;
  return html`
    <div class="row">
      <span class="body">
        <span class="title"><${MachineName} name=${machine} /></span>
        <span class="sub wrap">${line}${technical && row.build ? html` <span class="mono">${row.build.slice(0, 12)}</span>` : null}</span>
        ${run?.note ? html`<span class="sub wrap">${run.note}</span>` : null}
        ${run?.state === 'failed' ? html`<${Notice} error=${run.error} />` : null}
        ${row.problem && !run && isTooOld(row.problem) ? html`<${Notice} error=${row.problem} kind="neutral" />` : null}
      </span>
      ${state === 'new' && can && run?.state !== 'done'
        ? html`
            <button type="button" class=${only ? 'btn small primary waits' : 'btn small waits'} disabled=${locked || row.isAsked}
              aria-busy=${run?.state === 'busy' ? 'true' : undefined}
              aria-label=${run?.state === 'failed' ? `Try again to update ${machine}` : `Update ${machine}`} onClick=${onUpdate}>
              ${run?.state === 'failed' ? 'Try again' : 'Update'}
            </button>
          `
        : null}
    </div>
  `;
}
