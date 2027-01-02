// Check-up: what needs a look on every machine, with the repair where Legion knows one.

import { html, useEffect } from '../../vendor/preact-htm.js';
import { checkAction, checkLevel, checkTitle, joinNames, makeSure, summarizeCheckups } from '../../lib/manage.js';
import { routeHref } from '../../lib/route.js';
import { CodeText, Notice } from '../common.js';
import { keepState, sayLate } from '../kept.js';
import { Gaps, Headline, mayUse, useFleetRead, Waiting } from './parts.js';

/** The repair that runs and the one that failed: `{ fixing: { machine, id }, failed: { id, error } }`. */
const repairs = keepState();
const HERE = 'checkup';

export function CheckupScreen(props) {
  const { link, capsStore, snapshot, technical, onRegisterRefresh, onRequestConfirm } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({
    capsStore,
    machines,
    tool: 'meta.doctor',
    args: { quick: true },
    onRegisterRefresh,
  });
  const { fixing = null, failed = null } = repairs.use(HERE, (state) => Boolean(state.fixing));
  // Once a repair is over its machine is checked again, also when the screen was left meanwhile.
  useEffect(() => fixing && (() => {
    if (!repairs.get(HERE).fixing) reload([fixing.machine]);
  }), [fixing]);
  const sum = summarizeCheckups(reads);
  const busy = [...reads.values()].some((r) => r.busy);

  async function repair(machine, check, action) {
    const id = `${machine}:${check.id || check.name}`;
    async function run() {
      repairs.patch(HERE, { fixing: { machine, id }, failed: null });
      let failure = null;
      try {
        await makeSure(machine, () => link.call(action.tool, action.args, { on: machine }), async (error) => {
          const { checks } = await link.call('meta.doctor', { quick: true }, { on: machine });
          const left = checks.some((c) => `${machine}:${c.id || c.name}` === id && checkLevel(c) !== 'ok');
          // The old version can still be the one that runs, unless its download took too long.
          if (left && action.tool === 'meta.update' && error.code !== 'timeout') throw left;
          return !left;
        });
      } catch (error) {
        failure = { id, error };
        if (!repairs.watched(HERE)) sayLate(`${checkTitle(check)} on ${machine} was not repaired.`, error);
      }
      repairs.patch(HERE, { fixing: null, failed: failure });
    }
    if (action.tool !== 'meta.doctor') return run();
    return onRequestConfirm({
      title: `Clear this on ${machine}?`,
      summary: 'Only once you have looked at the roles and the paired devices there.',
      confirmLabel: 'Clear',
      danger: false,
      onConfirm: run,
    });
  }

  if (waiting) return html`<div class="manage"><${Waiting}>Checking…<//></div>`;

  const troubled = sum.machines.filter((m) => m.findings.length > 0);
  const checked = sum.machines.length;
  return html`
    <div class="manage">
      ${checked > 0
        ? html`
            <${Headline}
              level=${sum.bad ? 'bad' : sum.warn ? 'warn' : 'ok'}
              busy=${busy}
              action=${html`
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
                    : `All ${checked} machines are fine`
                : sum.total === 1
                  ? 'One thing needs a look'
                  : `${sum.total} things need a look`}
            <//>
          `
        : null}

      ${troubled.map(
        ({ machine, findings }) => html`
          <section key=${machine}>
            <p class="label">${machine}</p>
            <div class="list">
              ${findings.map((check) => {
                const id = `${machine}:${check.id || check.name}`;
                const found = checkAction(check, machine, { owner: props.nodeInfo?.whoami?.role === 'owner' });
                const action = found?.tool && !mayUse(props, machine, found.tool) ? null : found;
                return html`
                  <div key=${id} class="row manage-finding">
                    <span class=${`manage-mark ${checkLevel(check)}`} aria-hidden="true"></span>
                    <span class="body">
                      <span class="title">${checkTitle(check)}</span>
                      <span class="sub wrap"><${CodeText} text=${check.detail || ''} /></span>
                      ${check.hint && (technical || !action?.tool)
                        ? html`<span class="sub wrap"><${CodeText} text=${check.hint} /></span>`
                        : null}
                      ${failed?.id === id ? html`<${Notice} error=${failed.error} />` : null}
                    </span>
                    ${action?.tool
                      ? html`
                          <button type="button" class="btn small" disabled=${fixing !== null || reads.get(machine).busy}
                            aria-busy=${fixing?.id === id ? 'true' : undefined}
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
                    <p class="label">${machine}</p>
                    <dl class="manage-facts">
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

      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload} />
      ${checked === 0 && machines.every((m) => !m.reachable)
        ? html`<div class="empty">${machines.length ? `${joinNames(machines.slice(0, 3).map((m) => m.name))} must be on to be checked.` : 'There is no machine to check yet.'}</div>`
        : null}
    </div>
  `;
}
