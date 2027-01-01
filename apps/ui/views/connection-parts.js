// What the pages under Settings > Connections are built from.

import { html, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { routeHref } from '../lib/route.js';
import { splitRoleDescription } from '../lib/settings.js';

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
        ([name, value, opts]) => html`
          <div key=${name}>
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
        <span class="title" dir="auto">${title}</span>
        ${value ? html`<span class=${warn ? 'value warn' : 'value'}>${value}</span>` : null}
      </span>
      <span class="chev" aria-hidden="true">›</span>
    </a>
  `;
}

/** Roles as rows to choose from, each saying what it lets a device do. */
export function RoleChoice({ options, value, onChange, disabled = false, showNames = false }) {
  const titles = options.map((o) => splitRoleDescription(o.description, o.name).title);
  return html`
    <div class="choices" role="radiogroup" aria-label="Access">
      ${options.map((opt, i) => {
        const { title, detail } = splitRoleDescription(opt.description, opt.name);
        const twin = titles.indexOf(title) !== i || titles.lastIndexOf(title) !== i;
        const named = opt.name && title.toLowerCase() !== opt.name.toLowerCase() && (twin || showNames);
        return html`
          <label class="row choice" key=${opt.name || 'shared'}>
            <span class="body">
              <span class="title">${title}${named ? html` <span class="dim">${opt.name}</span>` : null}</span>
              ${detail ? html`<span class="sub wrap">${detail}</span>` : null}
            </span>
            <input
              type="radio"
              name="access"
              value=${opt.name}
              checked=${value === opt.name}
              disabled=${disabled}
              onChange=${() => onChange(opt.name)}
            />
          </label>
        `;
      })}
    </div>
  `;
}

/** Sentences below each other, as one paragraph of names and rights is hard to check. */
export const Lines = ({ of }) => of.map((line) => html`<span class="fact-line" key=${line}>${line}</span>`);

/** Comes up under what was chosen, where a form may end, and holds its button back: so it is shown. */
export function OwnerSwitch({ checked, onChange }) {
  const ref = useRef(null);
  useLayoutEffect(() => ref.current.scrollIntoView({ block: 'nearest' }), []);
  return html`
    <label ref=${ref} class="row switch row-switch owner-switch">
      <span class="body">
        <span class="title">Allow full owner access</span>
        <span class="sub wrap">It could also change who may do what, and remove you.</span>
      </span>
      <input type="checkbox" checked=${checked} onChange=${(e) => onChange(e.target.checked)} />
    </label>
  `;
}
