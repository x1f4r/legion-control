import { html, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { entryCategory, parentFilePath, selectAllEntries } from '../lib/files.js';
import { routeHref } from '../lib/route.js';

/** Starts choosing. While choosing by touch, it says how to take a whole range. */
export function SelectSlot({ onSelect, selecting }) {
  if (selecting) return html`<span class="range-hint"><small>Hold for range</small></span>`;
  if (!onSelect) return null;
  return html`
    <button type="button" class="folder-select" onClick=${() => onSelect(null)}>Select</button>
  `;
}

/**
 * The folders above this one. The title already names the folder itself, so the path does not:
 * at a machine's home only the machine is left to say, and inside that machine's own screen nothing.
 */
export function FolderPath({ machine, path, crumbs, onNavigate, onSelect = null, selecting = false, withSelect = true, inMachine = false }) {
  const trail = useRef(null);
  useLayoutEffect(() => {
    const el = trail.current;
    const mark = () => el.toggleAttribute('data-cut', el.scrollLeft > 1);
    const reveal = () => { el.scrollLeft = el.scrollWidth; mark(); };
    reveal();
    el.addEventListener('scroll', mark, { passive: true });
    // Select appears only after the listing arrives. Rotation can narrow the trail too.
    const observer = new ResizeObserver(reveal);
    observer.observe(el);
    return () => {
      observer.disconnect();
      el.removeEventListener('scroll', mark);
    };
  }, [machine, path, selecting, Boolean(onSelect)]);
  const parent = parentFilePath(path);
  const above = crumbs.slice(0, -1).filter((crumb) => !(inMachine && crumb.isMachine));
  // The machine and its home are one place. Only one of them is a link.
  const homeFollows = crumbs[1]?.label === 'Home' || crumbs[1]?.label === '~';
  return html`
    <nav class="where folder-path" aria-label="Where this folder is">
      ${parent && html`
        <button type="button" class="folder-up" disabled=${selecting} aria-label="Up one folder" title="Up one folder"
          data-drop-path=${parent}
          aria-keyshortcuts="Alt+ArrowUp Meta+ArrowUp"
          onClick=${() => onNavigate(machine, parent)}>
          <${Icon} name="up" />
        </button>
      `}
      <span class="folder-trail" ref=${trail}>
        ${above.map((crumb, i) => html`
          ${i > 0 && html`<i aria-hidden="true">›</i>`}
          ${crumb.isMachine && homeFollows
            ? html`<span class="folder-machine">${crumb.label}</span>`
            : html`
                <a
                  href=${routeHref({ section: 'files', view: 'folder', machine, path: crumb.path })}
                  data-drop-path=${crumb.path}
                  onClick=${(e) => {
                    e.preventDefault();
                    onNavigate(machine, crumb.path);
                  }}
                >${crumb.label}</a>
              `}
        `)}
      </span>
      ${withSelect && html`<${SelectSlot} onSelect=${onSelect} selecting=${selecting} />`}
    </nav>
  `;
}

// A mixed folder presents pictures, videos and directories first, then the remaining rows.
// Range selection and keyboard focus must follow that same order, including unmounted entries.
export function folderOrder(entries, mode) {
  if (mode !== 'grid') return { ordered: entries, grid: [], rows: entries };
  const grid = [];
  const rows = [];
  for (const entry of entries) {
    const category = entryCategory(entry);
    (entry.kind === 'dir' || category === 'image' || category === 'video' ? grid : rows).push(entry);
  }
  return { ordered: grid.concat(rows), grid, rows };
}

export function nextAfterDelete(ordered, items, focused) {
  const removed = new Set(items.map(item => item.path));
  const start = focused || ordered.find(item => removed.has(item.path));
  const index = ordered.indexOf(start);
  const keep = item => !removed.has(item.path);
  return (ordered.find((item, i) => i > index && keep(item)) || ordered.findLast(keep))?.path;
}

export function useFolderNavigation({
  root, machine, path, ordered, grid, selecting, selectedPaths, selectionAnchor, focusedFile,
  onSelect, onToggle, onCancel, onReveal, onNavigate, onRename, onNewFolder, onGoTo, onDelete,
}) {
  const localAnchor = useRef(null);
  const anchor = selectionAnchor || localAnchor;
  const pendingFocus = useRef(null);
  const typed = useRef({ prefix: '', time: 0 });

  useLayoutEffect(() => {
    if (!selecting) anchor.current = null;
    typed.current.prefix = '';
    pendingFocus.current = null;
  }, [machine, path]);

  // Entering selection mode replaces swipe wrappers. Restore focus to the new anchor.
  useLayoutEffect(() => {
    const target = pendingFocus.current || (!selecting && anchor.current);
    if (!selecting) anchor.current = null;
    pendingFocus.current = null;
    if (target) focusEntry(target, { restoring: true });
  }, [selecting]);

  // Loading the next page can insert new pictures above the focused "Other files" row.
  // Keep the virtual window on that row before its old scroll position unmounts it.
  useLayoutEffect(() => {
    const focused = document.activeElement;
    if (grid.length && focused?.matches('a.row[data-entry-path]') && root.current?.contains(focused)) {
      focused.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    }
  }, [grid.length]);

  function focusEntry(target, { restoring = false } = {}) {
    const el = root.current?.querySelector(`a[data-entry-path="${CSS.escape(target)}"]`);
    if (el) {
      el.focus({ preventScroll: true });
      // A click can land on a partially visible row. Keep it under the pointer
      // when selection changes. Arrow keys still reveal the entire next row.
      if (restoring) {
        const pane = el.closest('.scroll-container')?.getBoundingClientRect();
        const row = el.getBoundingClientRect();
        if (pane && row.bottom > pane.top && row.top < pane.bottom) return;
      }
      el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    } else {
      onReveal?.(target);
    }
  }

  function select(target, range, additive = false, from = null) {
    if (!onSelect) return;
    if (!selecting) pendingFocus.current = target;
    if (range) {
      // Tab can move focus without going through the arrow-key handler.
      const first = (!selecting && from) || anchor.current || from || selectedPaths.values().next().value;
      let start = ordered.findIndex((entry) => entry.path === first);
      const end = ordered.findIndex((entry) => entry.path === target);
      if (end < 0) return;
      // A refresh can remove the anchor. Never silently extend a stale range to row one.
      if (start < 0 && from) start = ordered.findIndex(item => item.path === from);
      if (start < 0) start = first ? end : 0;
      anchor.current = ordered[start].path;
      const paths = additive ? new Set(selectedPaths) : new Set();
      for (let i = Math.min(start, end); i <= Math.max(start, end); i++) paths.add(ordered[i].path);
      onSelect(paths);
    } else {
      anchor.current = target;
      if (selecting) onToggle(target);
      else onSelect(target);
    }
  }

  // Keep the window listener stable through scroll, thumbnail and selection updates.
  const keyHandler = useRef(null);
  useLayoutEffect(() => {
    keyHandler.current = (e) => {
      if (!onSelect || !root.current) return;
      if (e.defaultPrevented || e.isComposing || document.querySelector('.scrim, .viewer, [aria-modal="true"]')) return;
      const focused = e.target.closest?.('a[data-entry-path]');
      const inFolder = focused && root.current?.contains(focused);
      const mod = e.metaKey || e.ctrlKey;
      const key = e.key;
      if (key.length > 1 && key !== 'Shift') typed.current.prefix = '';
      if (selecting && key === 'Escape') {
        e.preventDefault();
        pendingFocus.current = focused?.dataset.entryPath;
        onCancel();
        return;
      }
      if (!inFolder && e.target !== document.body) return;
      // While a virtual row remounts, extend a range from its path, not the top of the list.
      const returning = !mod && key.startsWith('Arrow') ? focusedFile?.current : null;
      const currentPath = inFolder ? focused.dataset.entryPath : returning;
      const index = currentPath ? ordered.findIndex((item) => item.path === currentPath) : -1;
      const current = ordered[index];
      const parent = parentFilePath(path);
      if (mod && !e.altKey && key.toLowerCase() === 'a' && ordered.length) {
        e.preventDefault();
        if (!selecting) pendingFocus.current = current?.path || ordered[0].path;
        onSelect(selectAllEntries(ordered));
        return;
      }
      if (!selecting && !e.altKey && mod && e.shiftKey && key.toLowerCase() === 'n' && onNewFolder) {
        e.preventDefault();
        onNewFolder(machine, path);
        return;
      }
      if (!selecting && !e.altKey && mod && e.shiftKey && key.toLowerCase() === 'g') {
        e.preventDefault();
        onGoTo();
        return;
      }
      if (!selecting && (e.altKey || e.metaKey) && key === 'ArrowUp' && parent) {
        e.preventDefault();
        onNavigate(machine, parent);
        return;
      }
      if (current && !selecting && e.metaKey && key === 'ArrowDown') {
        e.preventDefault();
        focused.click();
        return;
      }
      if (onDelete && !e.altKey && !e.shiftKey && ((!mod && key === 'Delete') || (e.metaKey && key === 'Backspace'))) {
        const items = selecting ? ordered.filter((item) => selectedPaths.has(item.path)) : current ? [current] : [];
        if (items.length) {
          e.preventDefault();
          if (e.repeat) return;
          onDelete(machine, items, nextAfterDelete(ordered, items, current));
        }
        return;
      }
      if (mod || e.altKey || !ordered.length) return;
      if (key === 'F2' && !selecting && current && onRename) {
        e.preventDefault();
        onRename(current);
        return;
      }
      if (key === ' ' && current) {
        e.preventDefault();
        if (!e.repeat) select(current.path, e.shiftKey, false, current.path);
        return;
      }

      if (index < 0 && selecting && e.shiftKey && key.startsWith('Arrow') && selectedPaths.size) return;
      let next;
      if (key === 'Home') next = 0;
      else if (key === 'End') next = ordered.length - 1;
      else if (key === 'ArrowDown' || key === 'ArrowUp') {
        const columns = focused?.classList.contains('cell')
          ? getComputedStyle(focused.closest('.grid')).gridTemplateColumns.split(/\s+/).length
          : 1;
        if (index < 0) {
          // A pointer-only visit can restore a scroll position without a focused file.
          const pane = root.current.closest('.scroll-container');
          const head = pane?.querySelector('.folder-head')?.getBoundingClientRect().bottom;
          const top = head ?? pane?.getBoundingClientRect().top ?? 0;
          const visible = [...root.current.querySelectorAll('a[data-entry-path]')]
            .find(row => row.getBoundingClientRect().top >= top);
          next = visible ? ordered.findIndex(item => item.path === visible.dataset.entryPath) : 0;
        } else if (key === 'ArrowDown') next = index < grid.length ? Math.min(grid.length, index + columns) : index + 1;
        else next = index - columns;
      } else if (grid.length && (key === 'ArrowLeft' || key === 'ArrowRight')) {
        next = index + (key === 'ArrowLeft' ? -1 : 1);
      } else if (key.length === 1 && key !== ' ') {
        const now = performance.now();
        const value = key.toLocaleLowerCase();
        const prev = now - typed.current.time < 800 ? typed.current.prefix : '';
        const prefix = prev === value ? value : prev + value;
        typed.current = { prefix, time: now };
        for (let i = 0; i < ordered.length; i++) {
          const j = (Math.max(0, prefix === value ? index + 1 : index) + i) % ordered.length;
          if (ordered[j].name.toLocaleLowerCase().startsWith(prefix)) {
            next = j;
            break;
          }
        }
      }
      if (next == null) return;
      e.preventDefault();
      const target = ordered[Math.max(0, Math.min(ordered.length - 1, next))].path;
      if (e.shiftKey && key.length > 1) select(target, true, false, current?.path);
      else if (!selecting) anchor.current = target;
      focusEntry(target);
    };
  });
  useLayoutEffect(() => {
    const onKey = (event) => keyHandler.current(event);
    // Capture keyboard focus before the pointer moves it to the end of the range.
    const onPointer = (e) => {
      if (selecting || !e.shiftKey || !root.current?.contains(e.target)) return;
      const focused = document.activeElement;
      anchor.current = root.current.contains(focused) ? focused.dataset.entryPath : null;
    };
    window.addEventListener('pointerdown', onPointer, true);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onPointer, true);
      window.removeEventListener('keydown', onKey);
    };
  }, [selecting]);

  return select;
}
