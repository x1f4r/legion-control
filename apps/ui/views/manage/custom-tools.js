// Your tools: commands saved under a name, which every door of Legion can then run.

import { html, useRef, useState } from '../../vendor/preact-htm.js';
import { shortName } from '../../lib/format.js';
import { buildToolDefinition, makeSure, parseAsks, readFrom, toCommandLine, toolDisplayName, toToolName } from '../../lib/manage.js';
import { Notice, Sheet } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { change, useChanges } from '../kept.js';
import { ToolDetail } from '../tools.js';
import { ChoiceList, FormSheet, Gaps, mayUse, namesNow, SelectField, TextField, useFleetRead, Waiting } from './parts.js';

// The words for what a tool may do decide which roles may run it, so they are said plainly.
const EFFECTS = [
  { value: 'read', label: 'Only looks', detail: 'Everyone who may look can run it' },
  { value: 'write', label: 'Changes files', detail: 'Everyone who may change files can run it' },
  { value: 'exec', label: 'Does more', detail: 'Only for those who may run commands' },
  { value: 'destroy', label: 'Deletes something', detail: 'Only for those who may delete' },
  { value: 'power', label: 'Switches a machine off', detail: 'Only for those who may switch it off' },
  { value: 'admin', label: 'Changes Legion itself', detail: 'Only for owners' },
];

/** What `machine` has saved as `name`, or null. */
const readTool = (link, machine, name) =>
  readFrom(link, machine, 'ext.show', { name }).catch((error) => {
    if (error?.code !== 'not_found') throw error;
    return null;
  });

/** Whether `tool` says what `args` of ext.define ask for. */
const isSaved = (tool, args) =>
  Boolean(tool) &&
  ['description', 'effect', 'cmd', 'run'].every((key) => JSON.stringify(tool[key]) === JSON.stringify(args[key])) &&
  JSON.stringify(Object.keys(tool.params || {}).sort()) === JSON.stringify(Object.keys(args.params || {}).sort());

/** Whether `spec`, which a machine offers, is the tool its list shows. Someone else can have changed it. */
const isOffered = (spec, listed) =>
  Boolean(spec) &&
  ['description', 'effect'].every((key) => spec[key] === listed[key]) &&
  Object.keys(spec.input_schema?.properties || {}).sort().join() === [...(listed.params || [])].sort().join();

const NEW = 'new tool';

export function CustomToolsScreen(props) {
  const { link, capsStore, snapshot, nodeInfo, technical, onRequestConfirm, onEnsureAwake, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({ capsStore, machines, tool: 'ext.list', onRegisterRefresh });
  const [editing, setEditing] = useState(null);
  const [running, setRunning] = useState(null);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState(null);
  /** The tool pressed last, until its sheet opens. */
  const asked = useRef(null);
  const [opening, setOpening] = useState(null);
  const askFor = (id) => setOpening((asked.current = id));
  const changing = useChanges();
  const isChanging = (machine, name) => changing(machine, `tool ${name}`) !== null;
  // Until a new one is in the list, the next could take its name and replace it.
  const isAdding = machines.some((m) => changing(m.name, NEW));

  if (waiting) return html`<div class="manage"><${Waiting}>Reading your tools…<//></div>`;

  const groups = [...reads]
    .map(([machine, read]) => ({ machine, tools: read.value?.tools || [], broken: read.value?.broken || [] }))
    .filter((g) => g.tools.length + g.broken.length > 0);
  const empty = groups.length === 0 && [...reads.values()].some((r) => r.value);
  const places = machines.map((m) => m.name).filter((m) => reads.has(m) && mayUse(props, m, 'ext.define'));

  /** Asks for what a sheet shows. Only the tool pressed last opens one, and its row says a failure. */
  async function ask(machine, name, work) {
    const mine = `${machine}:${name}`;
    askFor(mine);
    setError(null);
    try {
      const show = await work();
      if (asked.current !== mine) return;
      askFor(null);
      show();
    } catch (err) {
      if (asked.current !== mine) return;
      askFor(null);
      setError({ id: mine, err });
    }
  }
  const open = (machine, tool) =>
    ask(machine, tool.name, async () => {
      // One whose meaning was changed since would run as what it was.
      const isKnown = reads.get(machine).isNow && isOffered(capsStore.get(machine).toolMap?.get(tool.name), tool);
      const entry = await capsStore.ensure(machine, { force: !isKnown });
      return () => setRunning({ machine, tool, spec: entry.toolMap.get(tool.name) || null });
    });
  const edit = (machine, name) =>
    ask(machine, name, async () => {
      const shown = await readFrom(link, machine, 'ext.show', { name });
      return () => setEditing({ machine, shown });
    });

  return html`
    <div class="manage">
      ${groups.map(
        ({ machine, tools, broken }) => html`
          <section key=${machine}>
            <h2 class="label"><${FileNameSingle} name=${machine} lines=${2} /></h2>
            <div class="list">
              ${tools.map(
                (t) => html`
                  <button key=${t.name} type="button" class=${isChanging(machine, t.name) || opening === `${machine}:${t.name}` ? 'row off' : 'row'} aria-busy=${opening === `${machine}:${t.name}` ? 'true' : undefined} disabled=${isChanging(machine, t.name)} onClick=${() => open(machine, t)}>
                    <span class="body">
                      <${FileNameSingle} className="title fn-title" name=${technical ? t.name : toolDisplayName(t.name)} lines=${2} />
                      <span class="sub wrap">${t.description}</span>
                    </span>
                  </button>
                  ${error?.id === `${machine}:${t.name}` ? html`<${Notice} error=${error.err} />` : null}
                `,
              )}
              ${broken.map(
                (b) => html`
                  <div key=${b.file} class="row manage-finding">
                    <span class="manage-mark bad" aria-hidden="true"></span>
                    <span class="body">
                      <span class="title">${b.file.split(/[\\/]/).pop()}</span>
                      <span class="sub wrap">${b.reason}${b.line ? ` (line ${b.line})` : ''}</span>
                    </span>
                  </div>
                `,
              )}
            </div>
          </section>
        `,
      )}
      ${empty
        ? html`<div class="empty">Save a command under a name, and you and your agents can run it from anywhere.</div>`
        : null}
      ${places.length > 0
        ? html`<div class=${empty ? 'manage-actions centred' : 'manage-actions'}>
            <button type="button" class="btn primary" disabled=${isAdding} aria-busy=${isAdding ? 'true' : undefined} onClick=${() => {
              askFor(null);
              setEditing({ machine: places.includes(nodeInfo?.node) ? nodeInfo.node : places[0], shown: null });
            }}>New tool</button>
          </div>`
        : null}
      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload} />

      ${running
        ? html`
            <${Sheet} title=${shortName(technical ? running.tool.name : toolDisplayName(running.tool.name))} onClose=${() => working || setRunning(null)} className="manage-sheet" isForm=${true}>
              ${running.spec
                ? html`<${ToolDetail} tool=${running.spec} allowed=${mayUse(props, running.machine, running.tool.name)}
                    initialTarget=${running.machine} hideTargetPicker=${true} nodeInfo=${nodeInfo} machines=${machines}
                    runningJobs=${snapshot?.runningJobs || []} link=${link} technical=${technical} onRunning=${setWorking}
                    onRequestConfirm=${onRequestConfirm} onEnsureAwake=${onEnsureAwake} />`
                : html`<p>${running.machine} does not offer it right now.</p>`}
              <div class="actions">
                ${mayUse(props, running.machine, 'ext.define')
                  ? html`<button type="button" class="btn" disabled=${working} onClick=${() => {
                      edit(running.machine, running.tool.name);
                      setRunning(null);
                    }}>Edit</button>`
                  : null}
                <button type="button" class="btn" disabled=${working} onClick=${() => setRunning(null)}>Close</button>
              </div>
            <//>
          `
        : null}
      ${editing
        ? html`<${ToolForm} key=${editing.shown?.name || 'new'} ...${editing} places=${places} link=${link}
            taken=${(name) => namesNow(reads.get(name), 'tools')}
            locked=${Boolean(editing.shown) && isChanging(editing.machine, editing.shown.name)}
            onClose=${() => setEditing(null)}
            onRemove=${editing.shown && mayUse(props, editing.machine, 'ext.remove')
              ? () =>
                  onRequestConfirm({
                    title: `Remove ${shortName(toolDisplayName(editing.shown.name))}?`,
                    doing: `Removing ${shortName(toolDisplayName(editing.shown.name))} from ${shortName(editing.machine)}`,
                    summary: machines.length > 1
                      ? `It is gone from ${shortName(editing.machine)}. A copy on another machine stays, and comes back when settings are shared.`
                      : `It is gone from ${shortName(editing.machine)}.`,
                    confirmLabel: 'Remove',
                    async onConfirm() {
                      const { machine, shown: { name } } = editing;
                      await change(machine, `tool ${name}`, async () => {
                        await makeSure(machine, () => link.call('ext.remove', { name }, { on: machine }), async () => !(await readTool(link, machine, name)));
                        capsStore.invalidate(machine);
                      });
                      // Another one can be open by now.
                      setEditing((now) => (now === editing ? null : now));
                    },
                  })
              : null}
            onSave=${async (machine, name, work) => {
              await change(machine, editing.shown ? `tool ${name}` : NEW, async () => {
                await work();
                capsStore.invalidate(machine);
              });
            }} />`
        : null}
    </div>
  `;
}

function ToolForm({ machine: first, shown, places, taken, link, locked, onClose, onRemove, onSave }) {
  const [machine, setMachine] = useState(first);
  const [title, setTitle] = useState(shown ? toolDisplayName(shown.name) : '');
  const [description, setDescription] = useState(shown?.description || '');
  const [command, setCommand] = useState(shown?.cmd || toCommandLine(shown?.run || []));
  const [asks, setAsks] = useState(Object.keys(shown?.params || {}).join(', '));
  const [effect, setEffect] = useState(shown?.effect || 'exec');
  const name = shown ? shown.name : toToolName(title);
  const clash = !shown && taken(machine).includes(name) ? `${machine} already has it` : null;
  const values = parseAsks(asks);
  return html`
    <${FormSheet}
      title=${shown ? `${shortName(toolDisplayName(shown.name))} on ${shortName(machine)}` : 'New tool'}
      doing=${`Saving ${shortName(toolDisplayName(name))} on ${shortName(machine)}`}
      submit="Save"
      ready=${Boolean(name && description.trim() && command.trim() && !clash)}
      locked=${locked}
      onClose=${onClose}
      onSubmit=${async () => {
        const args = buildToolDefinition({ name, description, command, effect, asks }, shown);
        await onSave(machine, name, () =>
          makeSure(machine, () => link.call('ext.define', args, { on: machine }), async () => isSaved(await readTool(link, machine, name), args)),
        );
      }}
    >
      ${shown
        ? null
        : html`
            <${TextField} label="Name" value=${title} placeholder="Free the GPU" onInput=${setTitle} problem=${clash}
              hint=${name ? html`<span class="mono">${name}</span>` : null} />
            <${SelectField} label="On" value=${machine} options=${places.map((m) => ({ value: m, label: m }))} onChange=${setMachine} />
          `}
      <${TextField} label="What it does" value=${description} onInput=${setDescription} autocapitalize="sentences" spellcheck=${true} />
      <${TextField} label="Command" value=${command} onInput=${setCommand} area=${true} plain=${false} />
      <${TextField} label="Asks for" value=${asks} placeholder="branch, message" onInput=${setAsks}
        hint=${values.length ? html`The command reads ${values.map((v, i) => html`${i ? ', ' : ''}<code>LEGION_ARG_${v.toUpperCase()}</code>`)}` : null} />
      <${ChoiceList} label="What it may do" options=${EFFECTS} value=${effect} onChange=${setEffect} />
      ${onRemove ? html`<button type="button" class="btn quiet manage-remove" onClick=${onRemove}>Remove this tool</button>` : null}
    <//>
  `;
}
