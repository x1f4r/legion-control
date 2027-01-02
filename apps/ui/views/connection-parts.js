// What the pages under Settings > Connections are built from.

import { html, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { routeHref } from '../lib/route.js';
import { splitRoleDescription } from '../lib/settings.js';
import { FileNameSingle } from './file-name.js';

export const LIST_HREF = routeHref({ section: 'settings', page: 'connections' });

export function subHref(sub, item) {
  return routeHref({ section: 'settings', page: 'connections', sub, item });
}

export function findTool(tools, name, allowedSet = null) {
  const spec = (tools || []).find((t) => t.name === name) || null;
  return spec && (!allowedSet || allowedSet.has(name)) ? spec : null;
}

// ── Shared pieces ────────────────────────────────────────────────────────────────────────────

/** What came of a press, brought into view each time `of` changes: the button can be a screen away. */
export function Outcome({ of, children }) {
  const ref = useRef(null);
  useLayoutEffect(() => {
    if (of) ref.current.scrollIntoView({ block: 'nearest' });
  }, [of]);
  return of ? html`<div ref=${ref}>${children}</div>` : null;
}

/** Names and values. `rows` are `[name, value, { mono }]`; empty values are left out. */
export function Facts({ rows }) {
  const shown = rows.filter((r) => r && r[1] != null && r[1] !== '' && r[1] !== false);
  if (shown.length === 0) return null;
  return html`
    <dl class="facts">
      ${shown.map(
        ([name, value, opts], i) => html`
          <div key=${i}>
            <dt>${name}</dt>
            <dd class=${opts?.mono ? 'mono' : undefined}>${value}</dd>
          </div>
        `,
      )}
    </dl>
  `;
}

/** A link to something, with the one fact about it at the end of its row. */
export function ValueRow({ href, title, value, warn = false, lead = null, selected = false }) {
  return html`
    <a
      class=${selected ? 'row value-row selected' : 'row value-row'}
      href=${href}
      aria-current=${selected ? 'page' : undefined}
    >
      ${lead}
      <span class="row-pair">
        <span class="title" dir="auto">${typeof title === 'string' ? html`<${FileNameSingle} name=${title} lines=${2} />` : title}</span>
        ${value ? html`<span class=${warn ? 'value warn' : 'value'}>${value}</span>` : null}
      </span>
      <span class="chev" aria-hidden="true">›</span>
    </a>
  `;
}

let choiceCount = 0;

/** One out of a few that each need a line of explanation. `said`: the label is for a screen reader only. */
export function ChoiceList({ label, said = false, options, value, onChange, disabled = false }) {
  const [name] = useState(() => `choice-${++choiceCount}`);
  return html`
    <fieldset class="choices" role="radiogroup" disabled=${disabled}>
      <legend class=${said ? 'sr-only' : undefined}>${label}</legend>
      ${options.map(
        (o) => html`
          <label class="row choice" key=${o.value}>
            <span class="body">
              <span class="title">${o.label}</span>
              ${o.detail ? html`<span class="sub wrap">${o.detail}</span>` : null}
            </span>
            <input type="radio" name=${name} checked=${o.value === value} onChange=${() => onChange(o.value)} />
          </label>
        `,
      )}
    </fieldset>
  `;
}

/** Roles to choose from, each saying what it lets a device do. */
export function RoleChoice({ options, showNames = false, ...rest }) {
  const roles = options.map((o) => ({ name: o.name, ...splitRoleDescription(o.description, o.name) }));
  const shown = roles.map(({ name, title, detail }) => {
    const twin = roles.filter((r) => r.title === title).length > 1;
    const named = name && title.toLowerCase() !== name.toLowerCase() && (twin || showNames);
    return { value: name, label: named ? html`${title} <span class="dim">${name}</span>` : title, detail };
  });
  return html`<${ChoiceList} label="Access" said options=${shown} ...${rest} />`;
}

/** Sentences below each other, as one paragraph of names and rights is hard to check. */
export const Lines = ({ of }) => of.map((line) => html`<span class="fact-line" key=${line}>${line}</span>`);

/** Comes up under what was chosen, where a form may end, and holds its button back: so it is shown. */
export function OwnerSwitch({ checked, disabled = false, onChange }) {
  const ref = useRef(null);
  useLayoutEffect(() => ref.current.scrollIntoView({ block: 'nearest' }), []);
  return html`
    <label ref=${ref} class="row switch row-switch owner-switch">
      <span class="body">
        <span class="title">Allow full owner access</span>
        <span class="sub wrap">It could also change who may do what, and remove you.</span>
      </span>
      <input type="checkbox" checked=${checked} disabled=${disabled} onChange=${(e) => onChange(e.target.checked)} />
    </label>
  `;
}
