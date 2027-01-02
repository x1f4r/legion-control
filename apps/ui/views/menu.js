// A short list of actions: a popover beside its button on wide windows, a sheet on a phone.

import { html, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { FileNameSingle } from './file-name.js';

const GAP_PX = 6;
const EDGE_PX = 8;

/**
 * Takes an overlay's own history entry away, then runs `then`. An overlay pushes an entry so Back
 * closes it; what it starts may push another, which must not meet a traversal still under way.
 */
export function leaveOverlay(flag, then = null) {
  if (!window.history.state?.[flag]) {
    then?.();
    return;
  }
  window.addEventListener('popstate', () => then?.(), { once: true });
  window.history.back();
}

/** Pushes a history entry while mounted, so Back (the system's gesture too) calls `onBack`. */
function useBackEntry(flag, onBack) {
  const onBackRef = useRef(onBack);
  onBackRef.current = onBack;
  useLayoutEffect(() => {
    try {
      window.history.pushState({ ...window.history.state, [flag]: true }, '');
    } catch {
      return undefined;
    }
    const onPop = () => {
      if (!window.history.state?.[flag]) onBackRef.current();
    };
    window.addEventListener('popstate', onPop);
    return () => window.removeEventListener('popstate', onPop);
  }, [flag]);
}

/**
 * `items`: `{ key, label, disabled, onSelect }`. `anchor` is the button the popover belongs to, or a
 * function that finds it. `onClose` unmounts the menu; the chosen action runs after it has gone.
 */
export function Menu({ title, items, anchor, onClose, children = null, note = null }) {
  const ref = useRef(null);
  const boxRef = useRef(null);
  useBackEntry('legionMenu', onClose);

  function place() {
    const el = ref.current;
    const button = typeof anchor === 'function' ? anchor() : anchor;
    if (!el || !button?.isConnected) return;
    const at = button.getBoundingClientRect();
    const box = boxRef.current;
    const rtl = getComputedStyle(button).direction === 'rtl';
    const left = rtl ? at.left : at.right - box.offsetWidth;
    const below = at.bottom + GAP_PX;
    const fits = below + box.offsetHeight <= window.innerHeight - EDGE_PX;
    const top = fits ? below : at.top - GAP_PX - box.offsetHeight;
    el.style.setProperty('--x', `${Math.max(EDGE_PX, Math.min(left, window.innerWidth - box.offsetWidth - EDGE_PX))}px`);
    el.style.setProperty('--y', `${Math.max(EDGE_PX, top)}px`);
  }

  useLayoutEffect(() => {
    const el = ref.current;
    el.showModal();
    window.addEventListener('resize', place);
    return () => {
      window.removeEventListener('resize', place);
      el.close();
    };
  }, []);
  // What the menu shows can grow when the machine answers.
  useLayoutEffect(place);

  function leave(then = null) {
    leaveOverlay('legionMenu', then);
    onClose();
  }

  function keyDown(e) {
    const buttons = [...ref.current.querySelectorAll('button:not(:disabled)')];
    const at = buttons.indexOf(document.activeElement);
    const next = { ArrowDown: at + 1, ArrowUp: Math.max(at, 0) - 1, Home: 0, End: -1 }[e.key];
    if (next === undefined) return;
    e.preventDefault();
    buttons.at(next % buttons.length)?.focus();
  }

  return html`
    <dialog
      ref=${ref}
      class="menu"
      aria-label=${title}
      onKeyDown=${keyDown}
      onCancel=${(e) => {
        e.preventDefault();
        leave();
      }}
      onClick=${(e) => {
        if (e.target === ref.current) leave();
      }}
    >
      <div class="menu-box" ref=${boxRef}>
        <h2 class="menu-title"><${FileNameSingle} name=${title} lines=${2} /></h2>
        ${children}
        ${items.map(
          (item) => html`
            <button
              type="button"
              class="menu-item"
              key=${item.key || item.label}
              disabled=${Boolean(item.disabled)}
              onClick=${() => leave(item.onSelect)}
            >
              ${item.label}
            </button>
          `,
        )}
        ${note ? html`<p class="menu-note">${note}</p>` : null}
      </div>
    </dialog>
  `;
}

/** The three dots that open a `Menu`. */
export function MoreButton({ label, onOpen }) {
  return html`
    <button
      type="button"
      class="btn icon more-button"
      aria-label=${label}
      aria-haspopup="dialog"
      onClick=${(e) => onOpen(e.currentTarget)}
    >
      <${Icon} name="more" />
    </button>
  `;
}
