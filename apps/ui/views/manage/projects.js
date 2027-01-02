// Add a project: git folders a machine already has, or an address to clone from.

import { html, useEffect, useRef, useState } from '../../vendor/preact-htm.js';
import { leaveScreenFor } from '../../lib/history.js';
import { joinNames, makeSure, nameFoundProjects, readFrom, SEARCH_MS } from '../../lib/manage.js';
import { LONG_LINE, shortName } from '../../lib/format.js';
import { routeHref } from '../../lib/route.js';
import { UnreadNotice } from '../common.js';
import { Outcome } from '../connection-parts.js';
import { FileNameSingle } from '../file-name.js';
import { change, readAgain, sayLate, useChanges, useReadAgain } from '../kept.js';
import { busyProject, cloneProject } from '../projects.js';
import { Failure, FormSheet, Gaps, MachineSelect, mayUse, SelectField, TextField, useFleetRead, Waiting } from './parts.js';

/** Calls `tool` for a project. When the answer is lost, `isDone` reads it from the machine's list. */
const set = (link, machine, tool, args, isDone) =>
  makeSure(
    machine,
    () => link.call(tool, args, { on: machine }),
    async () => isDone((await readFrom(link, machine, 'proj.list')).projects.find((p) => p.name === args.name)),
  );

export function AddProjectScreen(props) {
  const { item = null, inMachine = false, link, capsStore, snapshot, nodeInfo, technical, onRequestConfirm, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const on = machines.filter((m) => m.reachable);
  // Once shown, a machine stays the one this is about, also when it goes off.
  const [picked, setPicked] = useState(item);
  const machine = picked || on.find((m) => m.name === nodeInfo?.node)?.name || on[0]?.name || null;
  const shown = machines.find((m) => m.name === machine);
  const isOn = Boolean(shown?.reachable);
  const [folder, setFolder] = useState('~');
  const [found, setFound] = useState(null);
  /** The project that was not added: `{ name, why }`. */
  const [error, setError] = useState(null);
  const [unseen, setUnseen] = useState(null);
  const [looking, setLooking] = useState(false);
  const [cloning, setCloning] = useState(false);
  const turn = useRef(0);
  /** The folder that was looked in last. What is typed now is not meant yet. */
  const looked = useRef(folder);
  // Moves when another machine is shown, or none any more. What ends after that belongs elsewhere.
  const place = useRef(0);
  const { reads, reload, pending } = useFleetRead({ capsStore, machines, tool: 'proj.list' });
  const changing = useChanges();
  /** The path of the folder that is being added, or `all`. */
  const adding = changing(machine, 'projects');

  async function look(where = looked.current) {
    if (!machine) return;
    looked.current = where;
    const mine = ++turn.current;
    setError(null);
    setLooking(true);
    try {
      const { value } = await readFrom(capsStore, machine, 'proj.discover', { root: where.trim() || '~' }, { ms: SEARCH_MS });
      if (mine !== turn.current) return;
      setFound(value);
      setUnseen(null);
    } catch (err) {
      if (mine === turn.current) {
        setFound({ found: [] });
        setUnseen(err);
      }
    } finally {
      if (mine === turn.current) setLooking(false);
    }
  }
  useEffect(() => {
    setPicked(machine);
    setFound(null);
    setError(null);
    setUnseen(null);
    if (isOn) look(folder);
    return () => {
      turn.current += 1;
      place.current += 1;
    };
  }, [machine, isOn]);
  const refresh = () => (isOn ? Promise.all([look(), reload([machine])]) : null);
  useEffect(() => onRegisterRefresh?.(refresh), [onRegisterRefresh, machine, isOn]);
  useReadAgain((name) => (name === machine && isOn ? look() : null));

  async function add(projects) {
    const here = place.current;
    setError(null);
    try {
      await change(
        machine,
        'projects',
        async () => {
          for (const p of projects) {
            await set(link, machine, 'proj.add', { name: p.name, path: p.path, ...(p.repo ? { repo: p.repo } : {}) }, (now) => now?.path === p.path).catch((error) => {
              throw { name: p.name, error };
            });
          }
        },
        projects.length > 1 ? 'all' : projects[0].path,
      );
    } catch ({ name, error: why }) {
      if (here === place.current) setError({ name, why });
      else sayLate(`${name} was not added on ${machine}.`, why);
    }
  }
  function remove(project) {
    onRequestConfirm({
      title: `Forget ${shortName(project.name)} on ${shortName(machine)}?`,
      summary: 'Its files stay where they are.',
      confirmLabel: 'Forget',
      onConfirm: () =>
        change(machine, `project ${project.name}`, () => set(link, machine, 'proj.remove', { name: project.name }, (now) => !now?.path)),
    });
  }

  if (!machine) return html`<div class="manage"><${Gaps} machines=${machines} reads=${new Map()} /></div>`;
  // Adding goes by the names the machine already has, so it waits for them.
  const { value: list, error: unread } = reads.get(machine) || {};
  const known = list?.projects || [];
  const isNew = (found?.found || []).filter((p) => !p.already_listed);
  const fresh = nameFoundProjects(isNew.filter((p) => !p.error), known);
  const closed = isNew.filter((p) => p.error).map((p) => p.name);
  const listed = known.filter((p) => p.path);
  const mayAdd = mayUse(props, machine, 'proj.add');
  return html`
    <div class="manage">
      <form class="manage-filter" onSubmit=${(e) => {
        e.preventDefault();
        look(folder);
      }}>
        ${inMachine ? null : html`<${MachineSelect} names=${on.map((m) => m.name)} value=${machine} onChange=${setPicked} />`}
        <input class="input" aria-label="Folder to look in" value=${folder} autocapitalize="off" autocomplete="off" spellcheck=${false}
          enterkeyhint="search" onInput=${(e) => setFolder(e.currentTarget.value)} />
        <button type="submit" class="btn" disabled=${looking || !isOn} aria-busy=${looking ? 'true' : undefined}>Look</button>
      </form>
      <${Outcome} of=${error}>
        <${Failure} title=${`${error?.name} was not added.`} error=${error?.why} technical=${technical} />
      <//>
      ${unseen && unseen.code !== unread?.code ? html`<${UnreadNotice} error=${unseen} onRetry=${() => look()} />` : null}
      <${Gaps} machines=${shown ? [shown] : []} reads=${reads} pending=${found ? pending.filter((name) => name === machine) : []} onRetry=${refresh} />
      ${!found
        ? shown?.reachable || (shown?.asking && !shown.unanswered) ? html`<${Waiting}>Looking for git folders…<//>` : null
        : fresh.length > 0
          ? html`
              <h2 class="label label-row"><span>Found</span>${found.truncated ? html`<span class="label-fact">There may be more deeper down</span>` : null}</h2>
              <div class="list">
                ${fresh.map(
                  (p) => html`
                    <div key=${p.path} class="row">
                      <span class="body">
                        <${FileNameSingle} className="title fn-title" name=${p.name} lines=${2} />
                        <span class="sub"><bdi title=${p.path}>${shortName(p.path, LONG_LINE)}</bdi></span>
                      </span>
                      ${mayAdd
                        ? html`<button type="button" class="btn small" disabled=${looking || adding !== null || !list} aria-busy=${adding === p.path ? 'true' : undefined} aria-label=${`Add ${p.name}`} onClick=${() => add([p])}>
                            Add
                          </button>`
                        : null}
                    </div>
                  `,
                )}
              </div>
            `
          : unseen || closed.length
            ? null
            : html`<p class="manage-gaps">${listed.length ? 'No other git folder there.' : 'No git folder there.'}</p>`}
      ${closed.length ? html`<p class="manage-gaps">${joinNames(closed)} could not be read.</p>` : null}
      ${mayAdd
        ? html`<div class="manage-actions">
            ${fresh.length > 1
              ? html`<button type="button" class="btn primary" disabled=${looking || adding !== null || !list} aria-busy=${adding === 'all' ? 'true' : undefined} onClick=${() => add(fresh)}>Add all ${fresh.length}</button>`
              : null}
            <button type="button" class="btn" onClick=${() => setCloning(true)}>Clone from an address</button>
          </div>`
        : null}
      ${listed.length > 0
        ? html`
            <h2 class="label">Already a project</h2>
            <div class="list">
              ${listed.map(
                (p) => html`
                  <div key=${p.name} class="row">
                    <span class="body">
                      <${FileNameSingle} className="title fn-title" name=${p.name} lines=${2} />
                      <span class="sub"><bdi title=${p.path}>${shortName(p.path, LONG_LINE)}</bdi></span>
                    </span>
                    ${mayUse(props, machine, 'proj.remove')
                      ? html`<button type="button" class="btn small" disabled=${Boolean(changing(machine, `project ${p.name}`))} aria-label=${`Forget ${p.name}`} onClick=${() => remove(p)}>Forget</button>`
                      : null}
                  </div>
                `,
              )}
            </div>
          `
        : null}
      ${cloning
        ? html`<${CloneForm} machine=${machine} places=${on.map((m) => m.name)} link=${link} onClose=${() => setCloning(false)}
            read=${(name) => reads.get(name)} reload=${reload}
            onStarted=${(name, project, isShown) => {
              setCloning(false);
              cloneProject({ link, on: name, name: project });
              if (isShown) leaveScreenFor(routeHref({ section: 'machines', machine: name, tab: 'projects' }));
              else readAgain(name);
            }} />`
        : null}
    </div>
  `;
}

function CloneForm({ machine: first, places, link, read, reload, onClose, onStarted }) {
  const [machine, setMachine] = useState(first);
  const [repo, setRepo] = useState('');
  const [name, setName] = useState('');
  const [named, setNamed] = useState(false);
  const shown = useRef(true);
  useEffect(() => () => {
    shown.current = false;
  }, []);
  const clean = (text) => text.replace(/[^\w.-]+/g, '-').replace(/^[^A-Za-z0-9]+/, '');
  // Adding a name that is known would change where that project comes from, so nothing is cloned
  // before the machine has said which ones it knows. One that is on no machine, after a clone from a
  // wrong address, takes the right one.
  const { value: list, error: unread } = read(machine) || {};
  useEffect(() => {
    if (unread) reload([machine]);
  }, [machine]);
  const clash = unread
    ? `${machine} did not say which names it already has`
    : (list?.projects || []).some((p) => p.name === name && (p.path || p.elsewhere?.length !== 0))
      ? `${machine} already has a project called ${name}`
      : null;
  return html`
    <${FormSheet} title="Clone a project" submit="Clone" quiet=${true} ready=${Boolean(repo.trim() && name && list && !clash)} onClose=${onClose}
      onSubmit=${async () => {
        const busy = busyProject(machine);
        if (busy) throw { code: 'busy', message: `${machine} is still working on ${busy}.`, hint: null };
        await set(link, machine, 'proj.add', { name, repo: repo.trim() }, (now) => now?.repo === repo.trim());
        onStarted(machine, name, shown.current);
      }}>
      <${TextField} label="Address" value=${repo} placeholder="https://git.example/me/notes.git" inputmode="url"
        onInput=${(v) => {
          setRepo(v);
          if (!named) setName(clean(v.trim().replace(/\/+$/, '').split(/[/:]/).pop().replace(/\.git$/, '')));
        }} />
      <${TextField} label="Name" value=${name} onInput=${(v) => {
        setNamed(v !== '');
        setName(clean(v));
      }} problem=${clash} hint=${!name ? null : list ? html`Goes to <code>~/projects/${name}</code>` : `Checking which names ${machine} already has…`} />
      <${SelectField} label="On" value=${machine} options=${places.map((m) => ({ value: m, label: m }))} onChange=${setMachine} />
    <//>
  `;
}
