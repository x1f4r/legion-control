// Check-up: what needs a look on every machine, with the repair where Legion knows one.

import { html } from '../../vendor/preact-htm.js';
import { shortName } from '../../lib/format.js';
import { checkAction, checkLevel, checkTitle, joinNames, makeSure, readFrom, summarizeCheckups } from '../../lib/manage.js';
import { routeHref } from '../../lib/route.js';
import { CodeText, Notice, useCutOff } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { Outcome } from '../connection-parts.js';
import { keepState, readAgain, sayLate } from '../kept.js';
import { Failure, Gaps, Headline, mayUse, useFleetRead, Waiting } from './parts.js';
import { update, useUpdates } from './versions.js';

/** By machine, the finding a repair runs for, and the repair that failed: `{ fixing: id, failed: { id, title, error } }`. */
const repairs = keepState();
const HERE = 'checkup';
const findingId = (machine, check) => `${machine}:${check.id || check.name}`;

export function CheckupScreen(props) {
  const { link, capsStore, snapshot, technical, onRegisterRefresh, onRefreshFleet, onRequestConfirm } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({
    capsStore,
    machines,
    tool: 'meta.doctor',
    args: { quick: true },
    onRegisterRefresh,
  });
  const repaired = repairs.use(HERE, (state) => Object.values(state).some((r) => r.fixing));
  const { runs, updating } = useUpdates();
  const cutOff = useCutOff();
  const sum = summarizeCheckups(reads);
  const busy = [...reads.values()].some((r) => r.busy);

  async function repair(machine, check, action) {
    if (action.tool === 'meta.update') {
      await update(props, machine, check.data?.newest?.version);
      return onRefreshFleet?.();
    }
    const id = findingId(machine, check);
    async function run() {
      repairs.patch(HERE, { [machine]: { fixing: id } });
      let failure = null;
      try {
        await makeSure(machine, () => link.call(action.tool, action.args, { on: machine }), async () => {
          const { checks } = await readFrom(link, machine, 'meta.doctor', { quick: true });
          return !checks.some((c) => findingId(machine, c) === id && checkLevel(c) !== 'ok');
        });
      } catch (error) {
        const what = `${checkTitle(check)} on ${shortName(machine)}`;
        failure = { id, title: `${what} was not repaired.`, error };
        if (!repairs.watched(HERE)) sayLate(`Repairing ${what}`, error);
      }
      readAgain(machine);
      repairs.patch(HERE, { [machine]: { failed: failure } });
    }
    if (action.tool !== 'meta.doctor') return run();
    return onRequestConfirm({
      title: `Clear this on ${shortName(machine)}?`,
      doing: `Clearing it on ${shortName(machine)}`,
      summary: 'Only once you have looked at the roles and the paired devices there.',
      confirmLabel: 'Clear',
      danger: false,
      onConfirm: run,
    });
  }

  if (waiting) return html`<div class="manage"><${Waiting}>Checking…<//></div>`;

  const troubled = sum.machines.filter((m) => m.findings.length > 0);
  const checked = sum.machines.length;
  const findings = new Map(troubled.map((m) => [m.machine, m.findings]));
  // What failed is said at its finding, or below when that is not on the list.
  const unsaid = Object.entries(runs)
    .filter(([m, { error }]) => error && !findings.get(m)?.some((c) => checkAction(c, m)?.tool === 'meta.update'))
    .map(([m, { error }]) => ({ title: `${shortName(m)} was not updated.`, error }));
  for (const [m, { failed }] of Object.entries(repaired)) if (failed && !findings.get(m)?.some((c) => findingId(m, c) === failed.id)) unsaid.push(failed);
  return html`
    <div class="manage">
      ${checked > 0
        ? html`
            <${Headline}
              level=${sum.bad ? 'bad' : sum.warn ? 'warn' : 'ok'}
              busy=${busy}
              action=${!cutOff && html`
                <button type="button" class="btn small" disabled=${busy} aria-busy=${busy ? 'true' : undefined} onClick=${() => reload()}>
                  Check again
                </button>
              `}
            >
              ${sum.total === 0
                ? checked === 1
                  ? `${sum.machines[0].machine} is fine`
                  : pending.length
                    ? `${checked} machines are fine so far`
                    : `${checked === machines.length ? 'All ' : ''}${checked} machines are fine`
                : sum.total === 1
                  ? 'One thing needs a look'
                  : `${sum.total} things need a look`}
            <//>
          `
        : null}

      ${troubled.map(
        ({ machine, findings }) => html`
          <section key=${machine}>
            <h2 class="label"><${FileNameSingle} name=${machine} lines=${2} /></h2>
            <div class="list">
              ${findings.map((check) => {
                const id = findingId(machine, check);
                const { fixing = null, failed } = repaired[machine] || {};
                const found = checkAction(check, machine, { owner: props.nodeInfo?.whoami?.role === 'owner' });
                const run = runs[machine];
                const mine = found?.tool === 'meta.update' ? run : null;
                // An updated machine can go on with its old version for a while.
                const isUpdated = mine?.state === 'done';
                const action = isUpdated || (found?.tool && !mayUse(props, machine, found.tool)) ? null : found;
                const problem = mine?.error || (failed?.id === id ? failed.error : null);
                return html`
                  <div key=${id} class="row manage-finding">
                    <span class=${`manage-mark ${checkLevel(check)}`} aria-hidden="true"></span>
                    <span class="body">
                      <span class="title">${checkTitle(check)}</span>
                      <span class="sub wrap"><${CodeText} text=${isUpdated ? `Updated${mine.version ? ` to ${mine.version}` : ''}` : check.detail || ''} /></span>
                      ${check.hint && !isUpdated && (technical || !action?.tool)
                        ? html`<span class="sub wrap"><${CodeText} text=${check.hint} /></span>`
                        : null}
                      ${problem ? html`<${Notice} error=${problem} />` : null}
                    </span>
                    ${action?.tool
                      ? html`
                          <button type="button" class="btn small" disabled=${fixing !== null || reads.get(machine).busy || (action.tool === 'meta.update' ? updating : run?.state === 'busy')}
                            aria-busy=${fixing === id || mine?.state === 'busy' ? 'true' : undefined}
                            aria-label=${`${action.label}: ${checkTitle(check)} on ${machine}`}
                            onClick=${() => repair(machine, check, action)}>
                            ${action.label}
                          </button>
                        `
                      : action
                        ? html`<a class="btn small" href=${routeHref(action.route)}
                            aria-label=${`${action.label} on ${machine}`}>${action.label}</a>`
                        : null}
                  </div>
                `;
              })}
            </div>
          </section>
        `,
      )}

      ${checked > 0
        ? html`
            <details class="manage-more">
              <summary>Everything that was checked</summary>
              ${sum.machines.map(
                ({ machine, checks }) => html`
                  <section key=${machine}>
                    <h2 class="label"><${FileNameSingle} name=${machine} lines=${2} /></h2>
                    <dl class="facts manage-facts">
                      ${checks.map(
                        (check, i) => html`
                          <div key=${check.id || i}>
                            <dt>${technical ? check.id || check.name : checkTitle(check)}</dt>
                            <dd><${CodeText} text=${check.detail || ''} /></dd>
                          </div>
                        `,
                      )}
                    </dl>
                  </section>
                `,
              )}
            </details>
          `
        : null}

      <${Outcome} of=${unsaid[0]?.error}>
        ${unsaid.map(({ title, error }) => html`<${Failure} key=${title} title=${title} error=${error} technical=${technical} />`)}
      <//>
      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload} />
      ${checked === 0 && machines.every((m) => !m.reachable && !m.asking)
        ? html`<div class="empty">${machines.length ? `${joinNames(machines.slice(0, 3).map((m) => m.name))} must be on to be checked.` : 'There is no machine to check yet.'}</div>`
        : null}
    </div>
  `;
}
