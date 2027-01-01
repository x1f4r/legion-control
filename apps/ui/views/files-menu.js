// Puts a menu beside the thing it is about. In a wide window the item and folder menus open at the
// pointer, or under the button that was pressed; on a phone they stay a sheet from the bottom edge.
import { useLayoutEffect, useRef } from '../vendor/preact-htm.js';

const EDGE = 8;
const GAP = 4;

// What was pressed last, by pointer or by key. A menu opens a moment after the press it answers.
let press = null;

function remember(e) {
  const button = e.target?.closest?.('button');
  const row = (button?.parentElement || e.target)?.closest?.('.entry-line, .swipe-row, [data-entry-path]');
  const byKey = e.type === 'keydown';
  press = { el: button || (byKey ? row : null), row, x: e.clientX, y: e.clientY };
}

for (const type of ['pointerdown', 'contextmenu', 'keydown']) {
  window.addEventListener(type, remember, { capture: true, passive: true });
}

function place(menu) {
  const room = menu.parentElement.getBoundingClientRect();
  const width = menu.offsetWidth;
  const height = menu.offsetHeight;
  const box = press.el?.isConnected ? press.el.getBoundingClientRect() : null;
  const isButton = press.el?.tagName === 'BUTTON';
  const at = box
    ? { x: isButton ? box.right - width : box.left + box.height, top: box.top - GAP, bottom: box.bottom + GAP }
    : { x: press.x, top: press.y, bottom: press.y };
  const fits = at.bottom + height <= room.bottom - EDGE;
  const y = fits || at.top - height < room.top + EDGE ? at.bottom : at.top - height;
  const clamp = (v, size, from, to) => Math.max(from + EDGE, Math.min(v, to - size - EDGE));
  menu.style.setProperty('--at-x', `${Math.round(clamp(at.x, width, room.left, room.right) - room.left)}px`);
  menu.style.setProperty('--at-y', `${Math.round(clamp(y, height, room.top, room.bottom) - room.top)}px`);
}

/** For a `Sheet` with the class `files-menu`: places it, and lets arrow keys walk through it. */
export function useMenu(onClose) {
  const close = useRef(onClose);
  close.current = onClose;
  useLayoutEffect(() => {
    const menu = document.querySelector('.sheet.files-menu');
    if (!menu) return undefined;
    // The row stays lit, so it is plain what the menu is about.
    const row = press?.row;
    row?.setAttribute('data-menu-open', '');
    if (press && getComputedStyle(menu).position === 'absolute') place(menu);
    const onKey = (e) => {
      const step = { ArrowDown: 1, ArrowUp: -1, Home: 0, End: 0 }[e.key];
      if (step === undefined) return;
      e.preventDefault();
      const items = [...menu.querySelectorAll('.row:is(button), .row input')];
      const at = items.indexOf(document.activeElement);
      const next = e.key === 'Home' ? 0 : e.key === 'End' ? items.length - 1 : at < 0 && step < 0 ? items.length - 1 : at + step;
      items[(next + items.length) % items.length]?.focus();
    };
    const onResize = () => {
      if (getComputedStyle(menu).position === 'absolute') close.current();
    };
    menu.addEventListener('keydown', onKey);
    window.addEventListener('resize', onResize);
    return () => {
      row?.removeAttribute('data-menu-open');
      menu.removeEventListener('keydown', onKey);
      window.removeEventListener('resize', onResize);
    };
  }, []);
}
