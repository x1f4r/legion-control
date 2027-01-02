// Dragging files onto a folder with a mouse or pen. It runs on pointer events, not on the browser's
// own drag and drop, which the app window of some systems keeps for itself.

import { useEffect, useRef } from '../vendor/preact-htm.js';

const START_PX = 6;
const EDGE_PX = 48;
const TARGETS = 'a[data-entry-path][data-kind="folder"], [data-drop-path]';

/**
 * `getItems(path)` names what a drag from that row carries, `canDrop(target, items)` whether the
 * folder under the pointer takes it, and `onDrop(target, items, { copy })` does it.
 * A target is `{ path, machine }`; `machine` is null for the folder's own machine.
 */
export function useFileDrag({ enabled, getItems, canDrop, onDrop }) {
  const live = useRef(null);
  live.current = { getItems, canDrop, onDrop };

  useEffect(() => {
    if (!enabled) return undefined;
    let press = null; // pressed, not moved yet
    let drag = null; // { items, ghost, over, copy, x, y }
    let frame = 0;

    function targetAt(x, y) {
      const el = document.elementFromPoint(x, y)?.closest(TARGETS);
      if (!el) return null;
      const target = {
        el,
        path: el.dataset.dropPath || el.dataset.entryPath,
        machine: el.dataset.dropMachine || null,
      };
      return live.current.canDrop(target, drag.items) ? target : null;
    }

    function aim() {
      const over = targetAt(drag.x, drag.y);
      if (over?.el !== drag.over?.el) {
        drag.over?.el.classList.remove('drop-target');
        over?.el.classList.add('drop-target');
      }
      drag.over = over;
      document.documentElement.dataset.fileDrag = over ? (drag.copy ? 'copy' : 'move') : 'none';
    }

    // A folder further down is reachable without letting go.
    function scrollAtEdge() {
      frame = 0;
      if (!drag) return;
      const pane = document.elementFromPoint(drag.x, drag.y)?.closest('.scroll-container');
      if (pane) {
        const box = pane.getBoundingClientRect();
        const up = box.top + EDGE_PX - drag.y;
        const down = drag.y - (box.bottom - EDGE_PX);
        const by = up > 0 ? -up : down > 0 ? down : 0;
        if (by) {
          const before = pane.scrollTop;
          pane.scrollTop += Math.round(by / 4);
          if (pane.scrollTop !== before) aim();
        }
      }
      frame = requestAnimationFrame(scrollAtEdge);
    }

    function begin(e) {
      const items = live.current.getItems(press.path);
      if (!items?.length) {
        press = null;
        return;
      }
      const ghost = document.createElement('div');
      ghost.className = 'file-drag';
      ghost.setAttribute('aria-hidden', 'true');
      ghost.textContent = items.length === 1 ? items[0].name : `${items.length} items`;
      document.body.append(ghost);
      drag = { items, ghost, over: null, copy: false, x: e.clientX, y: e.clientY };
      press = null;
      frame = requestAnimationFrame(scrollAtEdge);
    }

    function end() {
      cancelAnimationFrame(frame);
      drag?.ghost.remove();
      drag?.over?.el.classList.remove('drop-target');
      delete document.documentElement.dataset.fileDrag;
      drag = null;
      press = null;
    }

    function onDown(e) {
      end();
      if (e.button !== 0 || e.pointerType === 'touch' || e.shiftKey) return;
      const row = e.target.closest?.('a[data-entry-path]');
      if (row) press = { path: row.dataset.entryPath, x: e.clientX, y: e.clientY };
    }

    function onMove(e) {
      if (press) {
        if (!(e.buttons & 1)) press = null;
        else if (Math.hypot(e.clientX - press.x, e.clientY - press.y) > START_PX) begin(e);
      }
      if (!drag) return;
      e.preventDefault();
      drag.x = e.clientX;
      drag.y = e.clientY;
      drag.copy = e.ctrlKey || e.altKey;
      drag.ghost.style.setProperty('translate', `${e.clientX + 14}px ${e.clientY + 10}px`);
      aim();
    }

    function onUp(e) {
      if (!drag) {
        press = null;
        return;
      }
      const { over, items } = drag;
      const copy = e.ctrlKey || e.altKey;
      end();
      // The release would otherwise open whatever is under it.
      const swallow = (click) => {
        click.preventDefault();
        click.stopPropagation();
      };
      window.addEventListener('click', swallow, { capture: true, once: true });
      setTimeout(() => window.removeEventListener('click', swallow, { capture: true }), 0);
      if (over) live.current.onDrop({ path: over.path, machine: over.machine }, items, { copy });
    }

    function onKey(e) {
      if (!drag) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopImmediatePropagation();
        end();
      } else if (e.key === 'Control' || e.key === 'Alt') {
        drag.copy = e.type === 'keydown';
        aim();
      }
    }

    window.addEventListener('pointerdown', onDown, true);
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp, true);
    window.addEventListener('pointercancel', end);
    window.addEventListener('blur', end);
    window.addEventListener('keydown', onKey, true);
    window.addEventListener('keyup', onKey, true);
    return () => {
      end();
      window.removeEventListener('pointerdown', onDown, true);
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp, true);
      window.removeEventListener('pointercancel', end);
      window.removeEventListener('blur', end);
      window.removeEventListener('keydown', onKey, true);
      window.removeEventListener('keyup', onKey, true);
    };
  }, [enabled]);
}
