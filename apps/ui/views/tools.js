// All tools (technical mode) and the form that runs one tool, which Actions and Settings share.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { callOffWork, CodeText, Loading, MachineAway, Notice, ResultView, runsOnceOn, UnreadNotice, useWaitingWork } from './common.js';
import { sayLate } from './kept.js';
import { lookAtWork } from './power.js';
import { SplitView } from './split-view.js';
import { baseFileName, parentFilePath } from '../lib/files.js';
import { machineStanding, STANDING_WORDS } from '../lib/activity.js';
import { parseTransferTarget } from '../lib/folder-changes.js';
import { isOn } from '../lib/fleet.js';
import { splitFirstSentence } from '../lib/format.js';
import { toolDisplayName } from '../lib/manage.js';
import { routeHref } from '../lib/route.js';
import {
  buildArgs,
  describePowerConfirm,
  describeSchema,
  groupToolsByFamily,
  hasDryRun,
  initialValues,
  isEffectful,
  needsConfirmation,
  parseRawArgs,
  resolveToolTarget,
  unavailableReason,
  valuesFromArgs,
} from '../lib/schema.js';
import { waitingWork } from '../lib/wake.js';

/** How the open form of a tool runs it. Work that waited runs in the form that is open by then. */
const openForms = new Map();
/** They end what runs on a machine. */
const INTERRUPTS = new Set(['power.restart', 'power.shutdown', 'power.sleep', 'power.switch']);

function FieldHelp({ description }) {
  if (!description) return null;
  const { first, rest } = splitFirstSentence(description);
  return html`
    <small><${CodeText} text=${first} /></small>
    ${rest
      ? html`
          <details class="more">
            <summary>More</summary>
            <p><${CodeText} text=${rest} /></p>
          </details>
        `
      : null}
  `;
}

/** The errors without those of a field that was changed since. */
const withoutErrorsOf = (name) => (errors) =>
  Object.fromEntries(Object.entries(errors).filter(([path]) => path !== name && !path.startsWith(`${name}.`)));

/** `if_exists` as a person would say it: "If exists". Technical mode keeps the argument's own name. */
function fieldLabel(name, technical) {
  if (technical) return name;
  const words = name.replace(/_/g, ' ');
  return words.charAt(0).toUpperCase() + words.slice(1);
}

function FieldInput({ field, value, onChange, errors, path = field.name, idPrefix, technical }) {
  const id = `${idPrefix}-${field.name}`;
  const error = errors[path];
  const problem = { 'aria-invalid': error ? 'true' : undefined, 'aria-describedby': error ? `${id}-problem` : undefined };
  const said = error ? html`<small id=${`${id}-problem`} class="field-err">${error}</small>` : null;
  const label = fieldLabel(field.name, technical);
  const placeholder =
    field.defaultValue !== undefined ? String(field.defaultValue) : undefined;
  const helpParts = splitFirstSentence(field.description);

  if (field.kind === 'boolean') {
    return html`
      <div>
        <label class="switch" htmlFor=${id}>
          <span>
            <span class=${technical ? 'mono' : undefined}>${label}</span>
            ${helpParts.first
              ? html`<small class="help"><${CodeText} text=${helpParts.first} /></small>`
              : null}
          </span>
          <input
            id=${id}
            type="checkbox"
            ...${problem}
            checked=${Boolean(value)}
            onChange=${(e) => onChange(e.target.checked)}
          />
        </label>
        ${helpParts.rest
          ? html`
              <details class="more">
                <summary>More</summary>
                <p><${CodeText} text=${helpParts.rest} /></p>
              </details>
            `
          : null}
        ${said}
      </div>
    `;
  }

  if (field.kind === 'object') {
    const obj = value && typeof value === 'object' ? value : {};
    return html`
      <div class="field">
        <span>
          ${label}
          ${field.required ? null : html`<em>optional</em>`}
        </span>
        <${FieldHelp} description=${field.description} />
        <div class="nested">
          ${field.fields.map(
            (sub) => html`
              <${FieldInput}
                key=${sub.name}
                field=${sub}
                value=${obj[sub.name]}
                errors=${errors}
                path=${`${path}.${sub.name}`}
                onChange=${(nextVal) => onChange({ ...obj, [sub.name]: nextVal })}
                idPrefix=${id}
                technical=${technical}
              />
            `,
          )}
        </div>
        ${said}
      </div>
    `;
  }

  return html`
    <div class="field">
      <label htmlFor=${id} class="field-label">
        <span>
          ${label}
          ${field.required ? null : html`<em>optional</em>`}
        </span>
      </label>
      ${field.kind === 'enum'
        ? html`
            <select id=${id} ...${problem} value=${value ?? ''} onChange=${(e) => onChange(e.target.value)}>
              <option value="">${placeholder ? `Default (${placeholder})` : 'Choose…'}</option>
              ${field.enumValues.map(
                (opt) => html`<option key=${opt} value=${opt}>${opt}</option>`,
              )}
            </select>
          `
        : field.kind === 'string-array' || field.kind === 'json'
          ? html`
              <textarea
                id=${id}
                ...${problem}
                value=${value ?? ''}
                onInput=${(e) => onChange(e.target.value)}
                placeholder=${field.kind === 'string-array' ? 'One item per line' : '{}'}
              ></textarea>
            `
          : html`
              <input
                id=${id}
                type="text"
                ...${problem}
                inputMode=${field.kind === 'integer'
                  ? 'numeric'
                  : field.kind === 'number'
                    ? 'decimal'
                    : undefined}
                value=${value ?? ''}
                onInput=${(e) => onChange(e.target.value)}
                placeholder=${placeholder}
                autocomplete="off"
                spellcheck="false"
              />
            `}
      <${FieldHelp} description=${field.description} />
      ${said}
    </div>
  `;
}

/** Where no tool is known: the machine that would say which there are has not, or there is none. */
export function NoTools({ machines = [], capsStore, children, ...rest }) {
  const here = machines.find((m) => m.thisNode);
  if (here && !isOn(here)) return html`<${MachineAway} machine=${here} ...${rest} />`;
  if (here && capsStore.isKnown(here.name)) return html`<div class="empty">${children}</div>`;
  const { error } = capsStore.get(here?.name);
  const ask = () => capsStore.ensure(here.name, { force: true }).catch(() => {});
  return error ? html`<${UnreadNotice} error=${error} onRetry=${ask} alone=${true} />` : html`<${Loading} label="Loading tools" from=${here?.name} />`;
}

/** What is added to the name of a machine that is not simply on. */
function howItStands(m) {
  const standing = machineStanding(m);
  return standing === 'on' ? '' : ` (${STANDING_WORDS[standing].toLowerCase()})`;
}

export function ToolDetail({
  tool,
  allowed,
  initialTarget = 'local',
  hideTargetPicker = false,
  nodeInfo,
  machines,
  link,
  folderChanges = null,
  technical = true,
  onRequestConfirm,
  onEnsureAwake,
  onRunning = null,
}) {
  const fields = useMemo(() => describeSchema(tool.input_schema), [tool.name]);
  const descParts = useMemo(() => splitFirstSentence(tool.description), [tool.description]);
  const key = `tool:${tool.name}:${initialTarget || 'local'}`;
  const waiting = useWaitingWork(key);
  // Someone who comes back finds the form as it waits.
  const [filled] = useState(() => waitingWork(key)?.form || {});
  const [values, setValues] = useState(() => filled.values || initialValues(tool.input_schema));
  const [rawMode, setRawMode] = useState(Boolean(filled.rawMode));
  const [rawText, setRawText] = useState(filled.rawText || '{}');
  const [targetMode, setTargetMode] = useState(filled.targetMode || initialTarget || 'local');
  const [multiTargets, setMultiTargets] = useState(filled.multiTargets || []);
  const [fieldErrors, setFieldErrors] = useState({});
  const [running, setRunning] = useState(false);
  const [events, setEvents] = useState([]);
  const [result, setResult] = useState(null);
  const [error, setError] = useState(null);
  const abortRef = useRef(null);
  const formRef = useRef(null);
  const locked = running || Boolean(waiting);
  const wrong = Object.keys(fieldErrors).length > 0;
  useEffect(() => onRunning?.(running), [running]);
  useLayoutEffect(() => {
    openForms.set(key, executeCallDirect);
    return () => {
      if (openForms.get(key) === executeCallDirect) openForms.delete(key);
    };
  });

  const localNode = nodeInfo?.node || 'this node';
  const machineList = machines || [];
  const machineNames = machineList.map((m) => m.name);
  const remoteMachines = machineList.filter((m) => m.name !== localNode);
  const answeringNames = machineList
    .filter((m) => m.name === localNode || m.reachable)
    .map((m) => m.name);
  const skippedNames = machineList
    .filter((m) => m.name !== localNode && !m.reachable)
    .map((m) => m.name);
  const isSingleRemote =
    targetMode !== 'local' && targetMode !== 'all' && targetMode !== 'multi';

  useEffect(() => {
    return () => {
      if (abortRef.current) {
        abortRef.current.abort();
        abortRef.current = null;
      }
    };
  }, []);

  function toggleRaw(nextRaw) {
    setError(null);
    setFieldErrors({});
    if (nextRaw) {
      const built = buildArgs(tool.input_schema, values);
      setRawText(JSON.stringify(built.args || {}, null, 2));
      setRawMode(true);
    } else {
      const parsed = parseRawArgs(rawText);
      if (!parsed.ok) {
        setError({ code: 'invalid_args', message: parsed.error, hint: null });
        return;
      }
      setValues(valuesFromArgs(tool.input_schema, parsed.args));
      setRawMode(false);
    }
  }

  function currentTarget() {
    return resolveToolTarget({
      targetMode,
      effect: tool.effect,
      localNode,
      answeringNames,
      skippedNames,
      multiTargets,
    });
  }

  function collectArgs() {
    if (rawMode) {
      const parsed = parseRawArgs(rawText);
      if (!parsed.ok) {
        setError({ message: parsed.error });
        return null;
      }
      setFieldErrors({});
      return parsed.args;
    }
    const built = buildArgs(tool.input_schema, values);
    if (!built.ok) {
      setFieldErrors(built.errors);
      window.setTimeout(() => formRef.current?.querySelector('[aria-invalid="true"]')?.focus());
      return null;
    }
    setFieldErrors({});
    return built.args;
  }

  function findOfflineMachineForCall(args, explicitOn) {
    if (tool.name === 'power.wake') return null;
    const byName = new Map(machineList.map((m) => [m.name, m]));
    if (typeof explicitOn === 'string' && explicitOn !== 'all') {
      const targetM = byName.get(explicitOn);
      if (targetM && !targetM.reachable) {
        return { machine: targetM, kind: 'action', label: `${args?.dry_run ? 'dry run' : 'run'} ${technical ? tool.name : toolDisplayName(tool.name)}` };
      }
    }
    if (tool.name === 'fs.transfer' && args && typeof args === 'object') {
      const name = baseFileName(parseTransferTarget(args.from, localNode)?.path) || 'files';
      const verb = args.move ? 'move' : 'send';
      for (const key of ['from', 'to']) {
        const m = byName.get(parseTransferTarget(args[key])?.machine);
        if (m && !m.reachable) return { machine: m, kind: 'transfer', label: `${verb} ${name} ${key} ${m.name}` };
      }
    }
    return null;
  }

  async function executeCall(args, explicitOn) {
    const on = explicitOn !== undefined ? explicitOn : currentTarget().on;
    const offline = onEnsureAwake ? findOfflineMachineForCall(args, on) : null;
    if (offline) {
      let out = null;
      const wakeRes = await onEnsureAwake(offline.machine, {
        kind: offline.kind,
        key,
        form: { values, rawMode, rawText, targetMode, multiTargets },
        label: offline.label,
        onContinue: async () => {
          const open = openForms.get(key);
          const answer = await (open || executeCallDirect)(args, on, (err) => {
            if (!open) sayLate(`${offline.kind === 'transfer' ? 'The transfer' : 'The action'} on ${offline.machine.name}`, err);
          });
          out = answer ?? null;
          return answer !== undefined;
        },
      });
      // One that cannot be woken gets today's plain error.
      if (wakeRes?.canWake !== false) return out;
    }
    return (await executeCallDirect(args, on)) ?? null;
  }

  /** What the tool answered, or undefined when it failed, which the form then says. */
  async function executeCallDirect(args, on, onFailed = null) {
    if (abortRef.current) abortRef.current.abort();
    const ctrl = new AbortController();
    abortRef.current = ctrl;
    setRunning(true);
    setError(null);
    setResult(null);
    setEvents([]);

    try {
      const out = await link.call(tool.name, args, {
        on,
        signal: ctrl.signal,
        onEvent(evt) {
          if (evt) setEvents((prev) => [...prev, evt]);
        },
      });
      setResult(out);
      if (folderChanges && !args?.dry_run && typeof on === 'string' && on !== 'all') {
        const machine = on;
        if ((tool.name === 'fs.mkdir' || tool.name === 'fs.remove' || tool.name === 'fs.write') && args?.path) {
          folderChanges.changed(machine, parentFilePath(args.path) || '~', { reason: tool.name });
        } else if ((tool.name === 'fs.move' || tool.name === 'fs.copy') && args?.to) {
          folderChanges.changed(machine, parentFilePath(args.to) || '~', { reason: tool.name });
          if (tool.name === 'fs.move' && args?.from) {
            folderChanges.changed(machine, parentFilePath(args.from) || '~', { reason: tool.name });
          }
        } else if (tool.name === 'fs.transfer' && args?.to && !out?.job?.id) {
          const dest = parseTransferTarget(args.to, machine);
          if (dest) folderChanges.changed(dest.machine, dest.dir, { reason: 'transfer' });
          if (args?.move && args?.from) {
            const src = parseTransferTarget(args.from, machine);
            if (src) folderChanges.changed(src.machine, src.dir, { reason: 'transfer' });
          }
        }
      }
      return out;
    } catch (err) {
      setError(err);
      onFailed?.(err);
      return undefined;
    } finally {
      // One that was stopped for the next must not end that one.
      if (abortRef.current === ctrl) {
        abortRef.current = null;
        setRunning(false);
      }
    }
  }

  function stop(e) {
    // By the end of this press the button may say Run again.
    e.preventDefault();
    if (waiting) callOffWork(key, e.currentTarget.form);
    else abortRef.current?.abort();
  }

  function handleRun(dryOnly) {
    if (locked) return;
    setError(null);
    const args = collectArgs();
    if (!args) return;

    const target = currentTarget();
    if (targetMode === 'all' && isEffectful(tool.effect) && target.machines.length === 0) {
      setError({
        code: 'unreachable',
        message: 'No answering machines are available to run this on.',
        hint: null,
      });
      return;
    }

    const toolHasDry = hasDryRun(tool.input_schema);
    if (dryOnly && toolHasDry) {
      executeCall({ ...args, dry_run: true }, target.on);
      return;
    }

    const effectiveDry = toolHasDry && Boolean(args.dry_run);
    const shouldConfirm =
      (needsConfirmation(tool.effect) || (targetMode === 'all' && isEffectful(tool.effect))) &&
      !effectiveDry;
    if (shouldConfirm) {
      const where = target.label;
      const frozenOn = Array.isArray(target.on) ? [...target.on] : target.on;
      const describe = (...work) => describePowerConfirm(tool.name, where, args, ...work);
      const copy = describe();
      onRequestConfirm({
        title: copy.title,
        doing: copy.doing,
        summary: copy.summary,
        look: INTERRUPTS.has(tool.name) ? () => lookAtWork(link, args.machine ? [args.machine] : [...target.machines], describe) : null,
        targetName: where,
        args,
        tool: tool.name,
        effect: tool.effect,
        confirmLabel: copy.confirmLabel,
        canDryRun: toolHasDry,
        async onDryRun() {
          return executeCall({ ...args, dry_run: true }, frozenOn);
        },
        async onConfirm() {
          // The sheet to wake a machine comes after this one.
          if (onEnsureAwake && findOfflineMachineForCall(args, frozenOn)) return () => executeCall(args, frozenOn);
          await executeCall(args, frozenOn);
          return null;
        },
      });
      return;
    }

    executeCall(args, target.on);
  }

  const toolHasDry = hasDryRun(tool.input_schema);
  const danger = needsConfirmation(tool.effect);
  const visibleFields = fields.filter((f) => !(danger && f.name === 'dry_run'));
  const where = currentTarget().label;
  const actionButtonLabel = danger
    ? describePowerConfirm(tool.name, where, values).buttonLabel
    : 'Run';
  const canSubmit = allowed || isSingleRemote;

  function toggleMulti(name) {
    setMultiTargets((prev) =>
      prev.includes(name) ? prev.filter((item) => item !== name) : [...prev, name],
    );
  }

  return html`
    <div data-typed data-hold=${running || result !== null || events.length > 0 || undefined}>
      <p class="lede"><${CodeText} text=${descParts.first} /></p>
      ${descParts.rest
        ? html`
            <details class="more">
              <summary>More about this</summary>
              <p><${CodeText} text=${descParts.rest} /></p>
            </details>
          `
        : null}

      ${!allowed && !isSingleRemote
        ? html`
            <${Notice}
              kind="warn"
              title="Unavailable for this device."
              hint=${unavailableReason(tool, nodeInfo?.whoami)}
            />
          `
        : null}

      ${!hideTargetPicker
        ? html`
            <label class="field" htmlFor="tool-target-on">
              <span>Run on</span>
              <select
                id="tool-target-on"
                value=${targetMode}
                disabled=${locked}
                onChange=${(e) => {
                  setTargetMode(e.target.value);
                  setError(null);
                  setResult(null);
                  setEvents([]);
                }}
              >
                <option value="local">
                  ${localNode === 'This computer' ? 'This computer' : `${localNode} (this machine)`}
                </option>
                ${remoteMachines.map((m) => {
                  return html`<option key=${m.name} value=${m.name}>${m.name}${howItStands(m)}</option>`;
                })}
                ${machineNames.length > 1
                  ? html`
                      <option value="all">
                        ${skippedNames.length > 0
                          ? `All on machines (${answeringNames.length} of ${machineNames.length})`
                          : 'All machines'}
                      </option>
                    `
                  : null}
                ${machineNames.length > 1
                  ? html`<option value="multi">Several machines</option>`
                  : null}
              </select>
              ${isSingleRemote
                ? html`
                    <small>
                      ${`${targetMode} checks its own tools and permissions.`}
                    </small>
                  `
                : targetMode === 'all' && skippedNames.length > 0
                  ? html`
                      <small>
                        ${`Skips ${skippedNames.join(', ')}.`}
                      </small>
                    `
                  : null}
            </label>
          `
        : null}

      ${!hideTargetPicker && targetMode === 'multi'
        ? html`
            <fieldset class="chips" aria-label="Select target machines" disabled=${locked}>
              ${machineList.map((m) => {
                const active = multiTargets.includes(m.name);
                return html`
                  <button
                    type="button"
                    key=${m.name}
                    class="chip-btn"
                    aria-pressed=${active ? 'true' : 'false'}
                    onClick=${() => toggleMulti(m.name)}
                  >
                    ${m.name}${m.name === localNode && !m.unanswered ? '' : howItStands(m)}
                  </button>
                `;
              })}
            </fieldset>
          `
        : null}

      ${technical
        ? html`
            <label class="switch">
              <span>Edit arguments as raw JSON</span>
              <input
                type="checkbox"
                checked=${rawMode}
                disabled=${locked}
                onChange=${(e) => toggleRaw(e.target.checked)}
              />
            </label>
          `
        : null}

      <form
        ref=${formRef}
        onSubmit=${(e) => {
          e.preventDefault();
          handleRun(false);
        }}
      >
        <fieldset disabled=${locked}>
          ${rawMode
            ? html`
                <label class="field" htmlFor="tool-raw-json">
                  <span>arguments <em>JSON object</em></span>
                  <textarea
                    id="tool-raw-json"
                    value=${rawText}
                    onInput=${(e) => setRawText(e.target.value)}
                    spellcheck="false"
                  ></textarea>
                </label>
              `
            : visibleFields.map(
                (field) => html`
                  <${FieldInput}
                    key=${field.name}
                    field=${field}
                    value=${values[field.name]}
                    errors=${fieldErrors}
                    idPrefix="arg"
                    technical=${technical}
                    onChange=${(nextVal) => {
                      setValues((prev) => ({ ...prev, [field.name]: nextVal }));
                      if (wrong) setFieldErrors(withoutErrorsOf(field.name));
                    }}
                  />
                `,
              )}
        </fieldset>

        ${error
          ? html`<${Notice} error=${error} />`
          : wrong
            ? html`<${Notice} title="Check the highlighted fields before running." />`
            : null}

        ${waiting
          ? html`
              <div key="waits" class="tool-waits">
                <span role="status">${runsOnceOn(waiting.machineName)}</span>
                <button type="button" class="btn small" onClick=${stop}>Cancel</button>
              </div>
            `
          : html`
              <div key="run" class="actions">
                ${danger && toolHasDry
                  ? html`
                      <button
                        type="button"
                        class="btn"
                        disabled=${!canSubmit || running}
                        onClick=${() => handleRun(true)}
                      >
                        Dry run
                      </button>
                    `
                  : null}
                <button
                  type=${running ? 'button' : 'submit'}
                  onClick=${running ? stop : undefined}
                  class=${running ? 'btn danger' : danger ? 'btn danger' : 'btn primary'}
                  disabled=${!canSubmit && !running}
                >
                  ${running ? 'Stop' : actionButtonLabel}
                </button>
              </div>
            `}
      </form>

      ${events.length > 0
        ? html`
            <h2 class="label">Events</h2>
            <pre class="out wrap">
${events.map(
              (evt, i) =>
                html`<span key=${i} class=${evt.kind === 'stderr' ? 'err' : ''}>
${evt.machine ? `[${evt.machine}] ` : ''}${typeof evt.data === 'string'
                  ? evt.data
                  : JSON.stringify(evt.data) + '\n'}</span>`,
            )}</pre>
          `
        : null}

      ${result !== null ? html`<${ResultView} value=${result} />` : null}
    </div>
  `;
}

export function ToolsView({
  route,
  tools,
  allowedSet,
  capsStore,
  nodeInfo,
  snapshot,
  link,
  folderChanges = null,
  wide,
  technical = true,
  onRequestConfirm,
  onEnsureAwake,
}) {
  const [query, setQuery] = useState('');
  const allowedList = useMemo(
    () => (allowedSet ? Array.from(allowedSet) : null),
    [allowedSet],
  );
  const groups = useMemo(
    () => groupToolsByFamily(tools || [], query, allowedList, nodeInfo?.whoami),
    [tools, query, allowedList, nodeInfo?.whoami],
  );

  const selectedName = wide ? route.tool || tools?.[0]?.name || null : route.tool || null;
  const selectedTool = (tools || []).find((t) => t.name === selectedName) || null;
  const selectedAllowed = selectedTool && allowedSet ? allowedSet.has(selectedTool.name) : true;
  const totalTools = (tools || []).length;
  const shownTools = groups.reduce((sum, g) => sum + g.tools.length, 0);

  const searchInputEl = totalTools > 0 && html`
    <input
      class="input plain"
      type="search"
      value=${query}
      onInput=${(e) => setQuery(e.target.value)}
      placeholder="Search tools"
      aria-label="Search tools"
    />
  `;

  function renderToolGroups(hideFirstLabel) {
    return html`
      <section>
        ${!hideFirstLabel ? searchInputEl : null}

        ${totalTools === 0
          ? html`<${NoTools} machines=${snapshot?.machines} capsStore=${capsStore} onEnsureAwake=${onEnsureAwake}>No tools available.<//>`
          : groups.length === 0
            ? html`<div class="empty" role="status">Nothing found.</div>`
            : groups.map(
                (group, idx) => html`
                  <div key=${group.family}>
                    ${!(hideFirstLabel && idx === 0) ? html`<h2 class="label">${group.family}</h2>` : null}
                    <div class="list">
                      ${group.tools.map((tool) => {
                        const selected = wide && tool.name === selectedName;
                        const cls = [
                          'row',
                          !tool.allowed ? 'off' : '',
                          selected ? 'selected' : '',
                        ]
                          .filter(Boolean)
                          .join(' ');
                        return html`
                          <a
                            key=${tool.name}
                            class=${cls}
                            href=${routeHref({ section: 'actions', allTools: true, tool: tool.name })}
                            aria-current=${selected ? 'true' : undefined}
                          >
                            <span class="body">
                              <span class="title mono">
                                <span title=${tool.name}>${tool.name}</span>
                                <span class=${`chip fx ${tool.effect}`}>${tool.effect}</span>
                              </span>
                              <span class="sub">
                                ${tool.allowed
                                  ? html`<${CodeText} text=${tool.summary} />`
                                  : tool.reason}
                              </span>
                            </span>
                          </a>
                        `;
                      })}
                    </div>
                  </div>
                `,
              )}
      </section>
    `;
  }

  if (wide) {
    const toolsCountFact =
      totalTools > 0
        ? query.trim()
          ? `${shownTools} of ${totalTools}`
          : String(totalTools)
        : null;

    return html`
      <${SplitView}
        leftTitle="All tools"
        leftFact=${toolsCountFact}
        leftTools=${searchInputEl}
        leftLabel=${groups[0]?.family || 'Tools'}
        leftBody=${renderToolGroups(true)}
        rightTitle=${selectedTool
          ? html`
              <span class="pane-title-words">
                <span class="pane-title-text">${selectedTool.name}</span>
                <span class=${`chip fx ${selectedTool.effect}`}>${selectedTool.effect}</span>
              </span>
            `
          : null}
        rightEmpty=${!selectedTool && totalTools > 0 ? 'Choose a tool on the left.' : null}
        rightBody=${selectedTool
          ? html`
              <${ToolDetail}
                key=${selectedTool.name}
                tool=${selectedTool}
                allowed=${selectedAllowed}
                nodeInfo=${nodeInfo}
                machines=${snapshot?.machines || []}
                link=${link}
                folderChanges=${folderChanges}
                technical=${technical}
                onRequestConfirm=${onRequestConfirm}
                onEnsureAwake=${onEnsureAwake}
              />
            `
          : null}
      />
    `;
  }

  if (route.tool && selectedTool) {
    return html`
      <${ToolDetail}
        key=${selectedTool.name}
        tool=${selectedTool}
        allowed=${selectedAllowed}
        nodeInfo=${nodeInfo}
        machines=${snapshot?.machines || []}
        link=${link}
        folderChanges=${folderChanges}
        technical=${technical}
        onRequestConfirm=${onRequestConfirm}
        onEnsureAwake=${onEnsureAwake}
      />
    `;
  }

  return renderToolGroups(false);
}
