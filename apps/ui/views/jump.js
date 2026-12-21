// A local index of places. A result always opens a screen, never runs a tool.
import { html, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { buildActionGroups } from '../lib/actions.js';
import { routeHref } from '../lib/route.js';

export function JumpButton({ onOpen, compact = false, disabled = false }) {
  const keys = navigator.platform?.startsWith('Mac') ? '⌘ K' : 'Ctrl K';
  return html`
    <button type="button" class=${compact ? 'btn icon jump-trigger' : 'jump-trigger'}
      title=${'Jump to (' + keys + ')'} aria-label="Jump to" aria-haspopup="dialog"
      aria-keyshortcuts="Control+k Meta+k" disabled=${disabled} onClick=${onOpen}>
      <${Icon} name="search" />
      ${!compact && html`<span>Jump to</span><kbd>${keys}</kbd>`}
    </button>
  `;
}

function destinations({ deviceNoun, machines, tools, allowedSet, showOffline, technical }) {
  const places = [];
  const add = (title, detail, icon, route, aliases = '') =>
    places.push({ title, detail, icon, href: routeHref(route), aliases });
  for (const [title, icon] of [['Machines', 'machines'], ['Files', 'files'], ['Activity', 'activity'],
    ['Actions', 'actions'], ['Settings', 'gear']]) {
    add(title, 'Legion', icon, { section: title.toLowerCase() }, title === 'Settings' ? 'technical details' : '');
  }
  for (const m of machines) {
    const checking = m.asking || m.status === 'asking';
    if (!showOffline && !m.reachable && !checking) continue;
    const state = m.reachable ? 'Machine' : checking ? 'Checking' : 'Offline';
    add(m.name, state, 'machines', { section: 'machines', machine: m.name });
    if (m.reachable) add(m.name, 'Power', 'power', { section: 'machines', machine: m.name, tab: 'power' },
      'restart reboot sleep shut down shutdown');
    if (m.reachable) add(m.name, 'Files', 'files', { section: 'files', view: 'folder', machine: m.name });
  }
  add('Favourites', 'Files', 'star', { section: 'files', view: 'favourites' });
  add('Recent', 'Files', 'timer', { section: 'files', view: 'recent' });
  add('This ' + deviceNoun, 'Settings', 'machines', { section: 'settings', page: 'device' });
  for (const page of ['Connections', 'Appearance', 'Refreshing', 'About']) {
    add(page, 'Settings', 'gear', { section: 'settings', page: page.toLowerCase() });
  }
  for (const { group, items } of buildActionGroups({ tools, allowedSet, technical })) {
    for (const item of items) {
      if (item.allowed) add(item.title, group, 'actions', { section: 'actions', action: item.id });
    }
  }
  if (technical) add('All tools', 'Actions', 'actions', { section: 'actions', allTools: true });
  return places;
}

export function JumpDialog(props) {
  const dialog = useRef(null);
  const input = useRef(null);
  const [query, setQuery] = useState('');
  const [index, setIndex] = useState(0);
  // Pin result order while open. A fleet refresh must not change what Enter opens.
  const [places] = useState(() => destinations(props));
  const terms = query.toLowerCase().trim().split(/\s+/);
  const matches = places.filter(({ title, detail, aliases }) => {
    const haystack = [title, detail, aliases].join(' ').toLowerCase();
    return terms.every((term) => haystack.includes(term));
  });

  useLayoutEffect(() => {
    const el = dialog.current;
    el.showModal();
    input.current.focus();
    return () => el.close();
  }, []);

  useLayoutEffect(() => {
    dialog.current.querySelector('[aria-selected=true]')?.scrollIntoView({ block: 'nearest' });
  }, [index, query]);

  function choose(place) {
    if (!place) return;
    if (place.href === location.hash) return props.onClose();
    if (history.state?.legionJump) {
      history.replaceState(null, '', place.href);
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    } else {
      location.hash = place.href;
    }
  }

  function keyDown(e) {
    if (e.isComposing || e.ctrlKey || e.metaKey || e.altKey) return;
    const count = matches.length;
    if (e.key === 'Enter') choose(matches[index]);
    else if (count && e.key === 'ArrowDown') setIndex((index + 1) % count);
    else if (count && e.key === 'ArrowUp') setIndex((index + count - 1) % count);
    else return;
    e.preventDefault();
  }

  return html`
    <dialog ref=${dialog} class="jump" aria-label="Jump to" aria-modal="true"
      onCancel=${(e) => { e.preventDefault(); props.onClose(); }}
      onClick=${(e) => { if (e.target === dialog.current) props.onClose(); }}>
      <div class="jump-content">
        <div class="jump-search">
          <${Icon} name="search" />
          <input ref=${input} role="combobox" aria-label="Find a destination" aria-controls="jump-list"
            aria-expanded="true" aria-autocomplete="list" aria-activedescendant=${matches.length ? 'place-' + index : undefined}
            autocomplete="off" spellcheck=${false} placeholder="Find a destination"
            onKeyDown=${keyDown} onInput=${(e) => { setQuery(e.currentTarget.value); setIndex(0); }} />
          <button type="button" class="btn icon" aria-label="Close Jump to" onClick=${props.onClose}>
            <${Icon} name="close" />
          </button>
        </div>
        <div id="jump-list" role="listbox" aria-label="Destinations">
          ${matches.map((place, i) => html`
            <div class="jump-place" role="option" key=${place.href} id=${'place-' + i}
              aria-selected=${String(index === i)} onClick=${() => choose(place)}>
              <${Icon} name=${place.icon} /><strong>${place.title}</strong><span>${place.detail}</span>
            </div>
          `)}
        </div>
        ${!matches.length && html`<p class="empty" role="status">No matches. Try a machine name or “Files”.</p>`}
      </div>
    </dialog>
  `;
}
