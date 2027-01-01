// The Projects section: the repositories a machine works on, pulling them and running their tasks.

import { html, useEffect, useState } from '../vendor/preact-htm.js';
import { Notice } from './common.js';
import { Menu, MoreButton } from './menu.js';
import { routeHref } from '../lib/route.js';

/** The last list of each machine, so coming back to it shows something at once. */
const seen = new Map();

/**
 * What runs on each machine and what came of it: `{ busy, output, failure, ctrl }`. It lives here
 * and not in the tab, because a pull or a task goes on while the person looks at something else.
 */
const works = new Map();
const watchers = new Set();

function changed(on, patch = null) {
  if (patch) works.set(on, { ...works.get(on), ...patch });
  for (const redraw of watchers) redraw();
}

/** One line about a project: where it is, its branch, and what is not committed. */
export function projectFacts(project) {
  if (!project.present) {
    const elsewhere = project.elsewhere || [];
    return elsewhere.length > 0 ? `On ${elsewhere.join(', ')}` : 'Not on this machine';
  }
  const git = project.status?.git;
  const changed = (git?.changed || 0) + (git?.staged || 0);
  return [
    git?.branch,
    changed > 0 ? `${changed} changed` : null,
    project.path,
  ]
    .filter(Boolean)
    .join(', ') || project.description || '';
}

export function ProjectsTab({ machine, link, allowedSet, onOpenJob, onRegisterRefresh = null }) {
  const [loadError, setLoadError] = useState(null);
  const [menu, setMenu] = useState(null);
  const [, redraw] = useState(0);
  const on = machine.name;
  const projects = seen.get(on) || null;
  const { busy = null, output = null, failure = null } = works.get(on) || {};
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);

  async function load() {
    try {
      const [listed, statuses] = await Promise.all([
        link.call('proj.list', {}, { on }),
        link.call('proj.status', {}, { on }).catch(() => ({ projects: [] })),
      ]);
      const byName = new Map((statuses?.projects || []).map((p) => [p.name, p]));
      const next = (listed?.projects || []).map((p) => ({ ...p, status: byName.get(p.name) || null }));
      seen.set(on, next);
      setLoadError(null);
      changed(on);
    } catch (error) {
      setLoadError(error);
    }
  }

  useEffect(() => {
    const watcher = () => redraw((n) => n + 1);
    watchers.add(watcher);
    load();
    return () => {
      watchers.delete(watcher);
      // What came of the last one was read. What still runs is shown again on the way back.
      if (!works.get(on)?.busy) works.delete(on);
    };
  }, [on]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(load);
  }, [onRegisterRefresh, on]);

  async function work(project, doing, run) {
    const ctrl = new AbortController();
    changed(on, { ctrl, busy: { name: project.name, doing }, failure: null, output: null });
    try {
      changed(on, { output: { name: project.name, ...(await run(ctrl.signal)) } });
      await load();
    } catch (error) {
      if (error?.code !== 'cancelled') changed(on, { failure: { name: project.name, error } });
    } finally {
      changed(on, { ctrl: null, busy: null });
    }
  }

  const pull = (project) =>
    work(project, 'Pulling…', async (signal) => {
      const res = await link.call('proj.pull', { project: project.name }, { on, signal });
      return { text: res?.summary || 'Up to date.' };
    });

  const clone = (project) =>
    work(project, 'Cloning…', async (signal) => {
      const res = await link.call('proj.clone', { project: project.name }, { on, signal });
      return { text: res?.path ? `Cloned to ${res.path}` : 'Cloned.' };
    });

  const runTask = (project, task) =>
    work(project, `Running ${task}…`, async (signal) => {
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
            changed(on, { output: { name: project.name, text } });
          },
        },
      );
      const job = res?.job || res?.id;
      if (job) return { text: `Started ${task}`, job };
      const said = text || `${res?.stdout || ''}${res?.stderr || ''}`;
      return { text: said || `${task} finished.`, failed: Boolean(res?.exit_code) };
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

  return html`
    <div class="section">
      ${loadError ? html`<${Notice} error=${loadError} onRetry=${load} />` : null}
      ${projects === null
        ? loadError
          ? null
          : html`<div class="empty late" role="status">Loading projects</div>`
        : projects.length === 0
          ? html`<div class="empty">${machine.name} has no projects.</div>`
          : html`
              <div class="list">
                ${projects.map((p) => {
                  const actions = actionsFor(p);
                  const front = actions.filter((a) => a.key !== 'folder').slice(0, 2);
                  const rest = actions.filter((a) => !front.includes(a));
                  const working = busy?.name === p.name;
                  const said = output?.name === p.name ? output : null;
                  return html`
                    <div class="item" key=${p.name}>
                      <div class=${working || front.length > 0 ? 'row item-row item-wrap' : 'row item-row'}>
                        <span class="body">
                          <span class="title">${p.name}</span>
                          <span class="sub">${working ? busy.doing : projectFacts(p)}</span>
                        </span>
                        <span class="item-actions">
                          ${working
                            ? html`
                                <button
                                  type="button"
                                  class="btn small"
                                  aria-label=${`Stop ${p.name}`}
                                  onClick=${() => works.get(on)?.ctrl?.abort()}
                                >
                                  Stop
                                </button>
                              `
                            : front.map(
                                (a) => html`
                                  <button
                                    type="button"
                                    key=${a.key}
                                    class="btn small"
                                    aria-label=${`${a.label}, ${p.name}`}
                                    disabled=${Boolean(busy)}
                                    onClick=${a.onSelect}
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
                      ${failure?.name === p.name ? html`<${Notice} error=${failure.error} />` : null}
                      ${said?.job
                        ? html`
                            <div class="item-more run-job" role="status">
                              <span>${said.text}</span>
                              <button type="button" class="btn small" onClick=${() => onOpenJob(said.job)}>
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
