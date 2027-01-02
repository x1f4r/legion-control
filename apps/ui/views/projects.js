// The Projects section: the repositories a machine works on, pulling them and running their tasks.

import { html, useEffect, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Loading, Notice, UnreadNotice } from './common.js';
import { FileNameSingle } from './file-name.js';
import { failedTitle, keepState, sayLate, useReadAgain } from './kept.js';
import { Menu, MoreButton } from './menu.js';
import { NOT_SAID } from '../lib/capabilities.js';
import { plainErrorMessage } from '../lib/errors.js';
import { callWithTimeout, READ_TIMEOUT_MS } from '../lib/fleet.js';
import { routeHref } from '../lib/route.js';
import { LONG_LINE, shortName } from '../lib/format.js';

/** The last list of each machine, so coming back to it shows something at once. */
const seen = new Map();

/** What runs on each machine and what came of it: `{ busy, output, failure, ctrl, loadError }`. */
const works = keepState();

/** The newest reading of each machine. What an earlier one still brings is older and dropped. */
const reading = new Map();

async function load(link, on) {
  const turn = Symbol(on);
  reading.set(on, turn);
  let loadError = null;
  try {
    const [listed, statuses] = await Promise.all([
      callWithTimeout(link, 'proj.list', {}, { on }, READ_TIMEOUT_MS),
      callWithTimeout(link, 'proj.status', {}, { on }, READ_TIMEOUT_MS).catch((error) => {
        // A machine that never tells it, or not to this device, has nothing to try again.
        if (!['denied', 'unknown_tool', 'unsupported'].includes(error?.code)) loadError = error;
        return null;
      }),
    ]);
    if (reading.get(on) !== turn) return;
    const known = loadError ? (seen.get(on) || []).map((p) => p.status).filter(Boolean) : statuses?.projects || [];
    const byName = new Map(known.map((p) => [p.name, p]));
    seen.set(on, (listed?.projects || []).map((p) => ({ ...p, status: byName.get(p.name) || null })));
  } catch (error) {
    loadError = error;
  }
  if (reading.get(on) === turn) works.patch(on, { loadError });
}

/** Keeps `on` for one thing for one project, until `busy` is taken away again. */
function reserve(on, name, doing) {
  const { busy } = works.get(on);
  if (busy) throw { code: 'busy', message: `${on} is still working on ${busy.name}.`, hint: null };
  const ctrl = new AbortController();
  works.patch(on, { ctrl, busy: { name, doing }, failure: null, output: null });
  return ctrl;
}

/** Runs one thing for a project, for which `ctrl` keeps the machine. */
async function work({ link, on, name, doing, run, ctrl = reserve(on, name, doing) }) {
  const what = `${doing.replace('…', '')}${doing.startsWith('Running') ? ' for' : ''} ${name} on ${on}`;
  const late = (error = null) => works.watched(on) || sayLate(what, error);
  try {
    const output = { name, ...(await run(ctrl.signal)) };
    works.patch(on, { output });
    if (output.failed) late();
    await load(link, on);
  } catch (error) {
    if (error?.code !== 'cancelled') {
      works.patch(on, { failure: { name, title: failedTitle(what, error), error } });
      late(error);
    }
  } finally {
    works.patch(on, { ctrl: null, busy: null });
  }
}

/**
 * Clones a project once `record` has put it on the list of `on`, which throws what goes wrong there.
 * The clone goes on after that: the Projects tab shows how it goes and can stop it.
 */
export async function cloneProject({ link, on, name, record = null }) {
  const doing = 'Cloning…';
  const ctrl = reserve(on, name, doing);
  const free = () => works.patch(on, { ctrl: null, busy: null });
  try {
    await record?.();
  } catch (error) {
    free();
    throw error;
  }
  // It can be stopped before it began.
  if (ctrl.signal.aborted) return free();
  work({
    link,
    on,
    name,
    doing,
    ctrl,
    run: async (signal) => {
      const res = await link.call('proj.clone', { project: name }, { on, signal });
      return { text: res?.path ? `Cloned to ${res.path}` : 'Cloned.' };
    },
  });
}

/** One line about a project: where it is, its branch, and what is not committed. */
export function projectFacts(project) {
  if (!project.present) {
    const elsewhere = project.elsewhere || [];
    return elsewhere.length > 0 ? `On ${elsewhere.map((name) => shortName(name)).join(', ')}` : 'Not on this machine';
  }
  const git = project.status?.git;
  const changed = (git?.changed || 0) + (git?.staged || 0);
  return [
    git?.branch,
    changed > 0 ? `${changed} changed` : null,
    shortName(project.path, LONG_LINE),
  ]
    .filter(Boolean)
    .join(', ') || project.description || '';
}

/** `away`: what is shown while the machine is off. What broke off with it is said above that. */
export function ProjectsTab({ machine, away = null, link, allowedSet, onOpenJob, onRegisterRefresh = null }) {
  const [menu, setMenu] = useState(null);
  const on = machine.name;
  const { busy = null, output = null, failure = null, loadError = null } = works.use(on, (w) => Boolean(w.busy));
  // The rows come with their buttons.
  const known = allowedSet === NOT_SAID ? null : seen.get(on) || null;
  // One that is being cloned may not be on the list yet.
  const projects = known && busy && !known.some((p) => p.name === busy.name) ? [...known, { name: busy.name }] : known;
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);

  useEffect(() => {
    if (!away) load(link, on);
  }, [on, !away]);
  useReadAgain((name) => (name === on ? load(link, on) : null));

  useEffect(() => {
    if (away || typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => load(link, on));
  }, [onRegisterRefresh, on, !away]);

  // Stop takes the place of the button that started the work. Once it is over, the focus goes back
  // to that button, unless it went somewhere else meanwhile.
  const listRef = useRef(null);
  const started = useRef(null);
  useLayoutEffect(() => {
    const at = started.current;
    if (busy || !at) return;
    started.current = null;
    if (document.activeElement && document.activeElement !== document.body) return;
    const row = [...(listRef.current?.children || [])].find((el) => el.dataset.name === at.name);
    (row?.querySelector(`[data-key="${CSS.escape(at.key)}"]`) || row?.querySelector('.item-actions button'))?.focus();
  }, [Boolean(busy)]);

  const start = (project, doing, run) => work({ link, on, name: project.name, doing, run });

  const pull = (project) =>
    start(project, 'Pulling…', async (signal) => {
      const res = await link.call('proj.pull', { project: project.name }, { on, signal });
      return { text: res?.summary || 'Up to date.' };
    });

  const clone = (project) => cloneProject({ link, on, name: project.name });

  const runTask = (project, task) =>
    start(project, `Running ${task}…`, async (signal) => {
      let text = '';
      const res = await link.call(
        'proj.run',
        { project: project.name, task },
        {
          on,
          signal,
          onEvent(evt) {
            if (evt?.kind !== 'stdout' && evt?.kind !== 'stderr') return;
            text += String(evt.data ?? '');
            works.patch(on, { output: { name: project.name, text } });
          },
        },
      );
      const job = res?.job || res?.id;
      if (job) return { text: `Started ${task}`, job };
      // What streams ends at a limit. The answer also holds the end of a long output.
      const whole = text && !res?.stdout_truncated && !res?.stderr_truncated;
      const said = whole ? text : `${res?.stdout || ''}${res?.stderr || ''}`;
      // A task ended by a signal, or stopped for running too long, has no exit code.
      const failed = Boolean(res?.exit_code || res?.signal || res?.timed_out);
      return { text: said || `${task} ${failed ? 'did not finish' : 'finished'}.`, failed };
    });

  function actionsFor(project) {
    if (!project.present) {
      return project.repo && may('proj.clone')
        ? [{ key: 'clone', label: 'Clone', onSelect: () => clone(project) }]
        : [];
    }
    return [
      ...(may('proj.pull') ? [{ key: 'pull', label: 'Pull', onSelect: () => pull(project) }] : []),
      ...(may('proj.run')
        ? (project.tasks || []).map((task) => ({
            key: `run:${task}`,
            label: `Run ${task}`,
            onSelect: () => runTask(project, task),
          }))
        : []),
      ...(project.path && may('fs.list')
        ? [
            {
              key: 'folder',
              label: 'Open folder',
              onSelect: () => {
                window.location.hash = routeHref({
                  section: 'files',
                  view: 'folder',
                  machine: on,
                  path: project.path,
                });
              },
            },
          ]
        : []),
    ];
  }

  const failureNotice = (title) => html`
    <${Notice}
      title=${title}
      error=${title ? null : failure.error}
      technical=${title ? true : undefined}
      hint=${title && plainErrorMessage(failure.error, '')}
      onDismiss=${() => works.patch(on, { failure: null })}
    />
  `;

  if (away) return html`<div class="section">${failure ? failureNotice(failure.title) : null}${away}</div>`;
  return html`
    <div class="section">
      ${loadError ? html`<${UnreadNotice} error=${loadError} onRetry=${() => load(link, on)} />` : null}
      ${/* Its row may be gone. */ failure && !projects?.some((p) => p.name === failure.name) ? failureNotice(failure.title) : null}
      ${projects === null
        ? loadError
          ? null
          : html`<${Loading} label="Loading projects" from=${on} />`
        : projects.length === 0
          ? html`<div class="empty">${shortName(machine.name)} has no projects.</div>`
          : html`
              <div class="list" ref=${listRef}>
                ${projects.map((p) => {
                  const actions = actionsFor(p);
                  const front = actions.filter((a) => a.key !== 'folder').slice(0, 2);
                  const rest = actions.filter((a) => !front.includes(a));
                  // Below, a list either way: else Preact takes the button after it out and back, and its focus is lost.
                  const working = busy?.name === p.name;
                  const said = output?.name === p.name ? output : null;
                  return html`
                    <div class="item" key=${p.name} data-name=${p.name}>
                      <div class=${working || front.length > 0 ? 'row item-row item-wrap' : 'row item-row'}>
                        <span class="body">
                          <${FileNameSingle} className="title fn-title" name=${p.name} lines=${2} />
                          <span class="sub" title=${p.path}>${working ? busy.doing : projectFacts(p)}</span>
                        </span>
                        <span class="item-actions">
                          ${working
                            ? [html`
                                <button
                                  key="stop"
                                  type="button"
                                  class="btn small"
                                  aria-label=${`Stop ${p.name}`}
                                  onClick=${() => works.get(on).ctrl?.abort()}
                                >
                                  Stop
                                </button>
                              `]
                            : front.map(
                                (a) => html`
                                  <button
                                    type="button"
                                    key=${a.key}
                                    data-key=${a.key}
                                    class="btn small"
                                    aria-label=${`${a.label}, ${p.name}`}
                                    disabled=${Boolean(busy)}
                                    onClick=${() => {
                                      started.current = { name: p.name, key: a.key };
                                      a.onSelect();
                                    }}
                                  >
                                    ${a.label}
                                  </button>
                                `,
                              )}
                          ${rest.length > 0
                            ? html`
                                <${MoreButton}
                                  label=${`More for ${p.name}`}
                                  onOpen=${(anchor) => setMenu({ anchor, title: p.name, items: rest })}
                                />
                              `
                            : null}
                        </span>
                      </div>
                      ${failure?.name === p.name ? failureNotice() : null}
                      ${said?.job
                        ? html`
                            <div class="item-more run-job" role="status">
                              <span>${said.text}</span>
                              <button type="button" class="btn small" aria-label=${`Follow output of ${p.name}`} onClick=${() => onOpenJob(said.job)}>
                                Follow output
                              </button>
                            </div>
                          `
                        : said?.text
                          ? html`
                              <div class="item-more" role="status">
                                ${said.failed ? html`<p class="run-meta failed">Failed</p>` : null}
                                <pre class="out wrap">${said.text}</pre>
                              </div>
                            `
                          : null}
                    </div>
                  `;
                })}
              </div>
            `}
      ${projects !== null && may('proj.discover') && may('proj.add')
        ? html`
            <div class="page-actions">
              <a class="btn" href=${routeHref({ section: 'actions', action: 'add-project', item: on })}>Add a project</a>
            </div>
          `
        : null}
      ${menu
        ? html`
            <${Menu}
              title=${menu.title}
              anchor=${menu.anchor}
              items=${menu.items.map((a) => ({
                ...a,
                disabled: Boolean(busy) && a.key !== 'folder',
              }))}
              onClose=${() => setMenu(null)}
            />
          `
        : null}
    </div>
  `;
}
