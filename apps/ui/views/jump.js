// "Jump to": one search over machines, places, settings and everything a person can do. Opening a
// result shows a screen; a power result asks to confirm first.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { jumpIndex, searchJump } from '../lib/actions.js';
import { shortName } from '../lib/format.js';
import { routeHref } from '../lib/route.js';

const GROUPS = ['Machines', 'Places', 'Actions'];

/** Whether something is marked before anything is typed. A finger has no Enter, so nothing is for it. */
const marksFirst = () => !window.matchMedia('(pointer: coarse)').matches;

export function jumpShortcut() {
  return navigator.platform?.startsWith('Mac') ? '⌘K' : 'Ctrl K';
}

/** Opens Jump to from a phone's header. Wide windows have it at the top of the rail. */
export function JumpButton({ onOpen }) {
  return html`
    <button type="button" class="btn icon" aria-label="Jump to" aria-haspopup="dialog" onClick=${onOpen}>
      <${Icon} name="search" />
    </button>
  `;
}

/** The search line and its results. `index` comes from `jumpIndex`; a dialog passes `onClose`. */
export function JumpList({ index, allowedSet, onChoose, onClose = null, autoFocus = false }) {
  const input = useRef(null);
  const list = useRef(null);
  const [query, setQuery] = useState('');
  const typed = query.trim();
  // Machines answer while this is open. What they add comes after what is listed already.
  const listed = useRef({ query: null, ids: [] });
  const found = useMemo(() => {
    const entries = searchJump(index, query);
    const { ids } = listed.current;
    const place = (e) => (ids.includes(e.id) ? ids.indexOf(e.id) : ids.length);
    if (listed.current.query === query) entries.sort((a, b) => place(a) - place(b));
    listed.current = { query, ids: entries.map((e) => e.id) };
    return entries;
  }, [index, query]);
  const withFiles = (entries, words) =>
    words && (!allowedSet || allowedSet.has('fs.find'))
      ? [
          ...entries,
          {
            id: 'files-search',
            title: `Search files for “${words}”`,
            icon: 'search',
            detail: '',
            href: routeHref({ section: 'files', view: 'search', query: { q: words } }),
          },
        ]
      : entries;
  const options = withFiles(found, typed);
  // The marked entry by its id: the list can change while it is open, and Enter opens what was
  // marked or nothing. Null is the first one, until something is typed or marked.
  const [marked, setMarked] = useState(null);
  const current = marked === null ? (marksFirst() ? Math.min(0, options.length - 1) : -1) : options.findIndex((e) => e.id === marked);

  useLayoutEffect(() => {
    if (autoFocus) input.current.focus({ preventScroll: true });
  }, []);
  useLayoutEffect(() => {
    list.current.querySelector('[aria-selected=true]')?.scrollIntoView({ block: 'nearest' });
  }, [current, query]);

  function keyDown(e) {
    if (e.isComposing || e.ctrlKey || e.metaKey || e.altKey) return;
    const count = options.length;
    if (e.key === 'Enter') {
      if (options[current]) onChoose(options[current]);
    } else if (count && e.key === 'ArrowDown') setMarked(options[(current + 1) % count].id);
    else if (count && e.key === 'ArrowUp') setMarked(options[current > 0 ? current - 1 : count - 1].id);
    else return;
    e.preventDefault();
  }

  const option = (entry) => {
    const i = options.indexOf(entry);
    return html`
      <div
        class="jump-option"
        role="option"
        key=${entry.id}
        id=${`jump-${i}`}
        aria-selected=${String(current === i)}
        onClick=${() => onChoose(entry)}
      >
        <span class="jump-mark" aria-hidden="true">
          ${entry.dot ? html`<span class=${entry.dot}></span>` : html`<${Icon} name=${entry.icon} />`}
        </span>
        <span class=${entry.mono ? 'jump-name mono' : 'jump-name'}>${shortName(entry.title)}</span>
        ${entry.detail ? html`<span class="jump-detail">${entry.detail}</span>` : null}
      </div>
    `;
  };

  return html`
    <div class="jump-content">
      <div class="jump-search">
        <${Icon} name="search" />
        <input
          ref=${input}
          role="combobox"
          aria-label="Jump to"
          aria-controls="jump-list"
          aria-expanded="true"
          aria-autocomplete="list"
          aria-activedescendant=${current >= 0 ? `jump-${current}` : undefined}
          autocomplete="off"
          autocapitalize="off"
          enterkeyhint="go"
          spellcheck=${false}
          placeholder="Machine, place or action"
          onKeyDown=${keyDown}
          onInput=${(e) => {
            const text = e.currentTarget.value;
            setQuery(text);
            setMarked(text.trim() ? withFiles(searchJump(index, text), text.trim())[0]?.id || '' : null);
          }}
        />
        ${onClose
          ? html`
              <button type="button" class="btn icon" aria-label="Close Jump to" onClick=${onClose}>
                <${Icon} name="close" />
              </button>
            `
          : null}
      </div>
      ${typed && found.length === 0
        ? html`<p class="jump-none" role="status">Nothing found.</p>`
        : null}
      <div id="jump-list" role="listbox" aria-label="Results" ref=${list}>
        ${typed
          ? options.map(option)
          : GROUPS.map((group) => {
              const entries = options.filter((e) => e.group === group);
              if (entries.length === 0) return null;
              return html`
                <div role="group" aria-label=${group} key=${group}>
                  <p class="label" aria-hidden="true">${group}</p>
                  ${entries.map(option)}
                </div>
              `;
            })}
      </div>
    </div>
  `;
}

/** The index as a page: where links to the former Actions screen lead. */
export function JumpPage({ source, wide, onChoose }) {
  const index = useMemo(() => jumpIndex(source), Object.values(source));
  return html`
    <div class="jump-page">
      <${JumpList} index=${index} allowedSet=${source.allowedSet} onChoose=${onChoose} autoFocus=${wide} />
    </div>
  `;
}

export function JumpDialog({ source, onChoose, onClose }) {
  const dialog = useRef(null);
  const index = useMemo(() => jumpIndex(source), Object.values(source));

  useEffect(() => () => dialog.current?.close(), []);
  useLayoutEffect(() => {
    dialog.current.showModal();
    dialog.current.querySelector('input').focus();
  }, []);

  return html`
    <dialog
      ref=${dialog}
      class="jump"
      aria-label="Jump to"
      aria-modal="true"
      onCancel=${(e) => {
        e.preventDefault();
        onClose();
      }}
      onClick=${(e) => {
        if (e.target === dialog.current) onClose();
      }}
    >
      <${JumpList} index=${index} allowedSet=${source.allowedSet} onChoose=${onChoose} onClose=${onClose} />
    </dialog>
  `;
}
