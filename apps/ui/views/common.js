// Shared UI primitives: meters, notices, sheets, copy button, QR code, swipe rows, and result viewer.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { formatErrorForDisplay } from '../lib/errors.js';
import { clampPct, formatElapsed, meterLevel, tokenizeCode } from '../lib/format.js';
import { classifyRowSwipe } from '../lib/gestures.js';
import { qrSvgData } from '../lib/qr.js';
import { buildTraceGeometry, TRACE_WINDOW_MS } from '../lib/machine-monitor.js';
import { classifyResult, fanOutEntries, isFanOut } from '../lib/result.js';

// Renders text with single-backtick spans turned into inline <code> elements (text nodes only).
export function CodeText({ text }) {
  const parts = tokenizeCode(text);
  return parts.map((part, i) =>
    part.code ? html`<code key=${i}>${part.text}</code>` : part.text,
  );
}

// Calls `fn` on the frame after the first paint, so a transition never runs on first paint.
function useAfterFirstPaint(fn) {
  useEffect(() => {
    if (typeof requestAnimationFrame !== 'function') return undefined;
    let second = 0;
    const first = requestAnimationFrame(() => {
      second = requestAnimationFrame(fn);
    });
    return () => {
      cancelAnimationFrame(first);
      if (second) cancelAnimationFrame(second);
    };
  }, []);
}

// Sets the --v custom property through CSSOM (allowed by strict style-src 'self' CSP), before the
// first paint so a bar never flashes empty. With `ease`, later changes slide (never the first).
export function Meter({ value, level, className = '', ease = false }) {
  const ref = useRef(null);
  const pct = clampPct(value);
  const lvl = level !== undefined ? level : meterLevel(pct);
  useLayoutEffect(() => {
    if (ref.current) {
      ref.current.style.setProperty('--v', String(pct));
    }
  }, [pct]);
  useAfterFirstPaint(() => {
    if (ease && ref.current) ref.current.classList.add('ease');
  });
  const cls = ['meter', lvl, className].filter(Boolean).join(' ');
  return html`<span ref=${ref} class=${cls}><i></i></span>`;
}

// Two minutes of activity as a line: newest at the right edge with a dot, 0 to 100 percent
// upwards, gaps left open. The path is redrawn on each sample; only the dot eases.
export function Trace({ samples, amber = false, windowMs = TRACE_WINDOW_MS }) {
  const dotRef = useRef(null);
  const geo = buildTraceGeometry(samples, { width: 100, height: 28, windowMs });
  useLayoutEffect(() => {
    if (dotRef.current && geo.dotY != null) {
      dotRef.current.style.setProperty('--y', `${geo.dotY}px`);
    }
  }, [geo.dotY]);
  useAfterFirstPaint(() => {
    if (dotRef.current) dotRef.current.classList.add('ease');
  });
  return html`
    <span class=${amber ? 'trace warn' : 'trace'} aria-hidden="true">
      <svg viewBox="0 0 100 28" preserveAspectRatio="none" focusable="false">
        <line class="trace-base" x1="0" y1="27.5" x2="100" y2="27.5" />
        ${geo.areas.map((d, i) => html`<path key=${`a${i}`} class="trace-area" d=${d} />`)}
        ${geo.lines.map((d, i) => html`<path key=${`l${i}`} class="trace-line" d=${d} />`)}
      </svg>
      ${geo.dotY != null ? html`<i ref=${dotRef} class="trace-dot"></i>` : null}
    </span>
  `;
}

// Inline progress bar for transfer and sync rows (uses CSSOM for --v to stay CSP-safe).
export function ProgressBar({ value, className = '' }) {
  const ref = useRef(null);
  const pct = clampPct(value);
  useEffect(() => {
    if (ref.current) {
      ref.current.style.setProperty('--v', String(pct));
    }
  }, [pct]);
  const cls = ['progress', className].filter(Boolean).join(' ');
  return html`<span ref=${ref} class=${cls} role="progressbar" aria-valuenow=${pct} aria-valuemin="0" aria-valuemax="100"><i></i></span>`;
}

export function Notice({
  error,
  title,
  message,
  hint,
  kind = 'bad',
  className = '',
  technical,
  deviceNoun,
  onDismiss,
}) {
  const isTech =
    typeof technical === 'boolean'
      ? technical
      : typeof document !== 'undefined' && document.documentElement?.dataset?.technical === 'true';
  const noun =
    deviceNoun ||
    (typeof document !== 'undefined' && document.documentElement?.dataset?.deviceNoun) ||
    'device';
  const formatted = formatErrorForDisplay({
    error,
    title,
    message,
    hint,
    technical: isTech,
    deviceNoun: noun,
  });
  const heading = formatted.heading;
  const detail = formatted.detail;
  const machine = formatted.machinePrefix;
  const canRepair = formatted.canRepair;
  if (!heading) return null;
  const cls = [
    'notice',
    kind === 'bad' ? 'bad' : kind === 'neutral' ? 'neutral' : '',
    className,
  ]
    .filter(Boolean)
    .join(' ');
  return html`
    <div class=${cls} role="status">
      <strong>${machine}${heading}</strong>
      ${detail ? html`<span><${CodeText} text=${detail} /></span>` : null}
      ${canRepair || typeof onDismiss === 'function'
        ? html`
            <div class="actions">
              ${canRepair
                ? html`
                    <button
                      type="button"
                      class="btn small primary"
                      onClick=${() => window.dispatchEvent(new CustomEvent('legion:open-pairing'))}
                    >
                      Pair again
                    </button>
                  `
                : null}
              ${typeof onDismiss === 'function'
                ? html`
                    <button type="button" class="btn small" onClick=${onDismiss}>Dismiss</button>
                  `
                : null}
            </div>
          `
        : null}
    </div>
  `;
}

// Quiet one-line note shown once on an older machine's screen and at the top of its Files.
export function OlderMachineNote({ machine, version = null, build = null, missing = [], technical = false }) {
  if (!machine || !Array.isArray(missing) || missing.length === 0) return null;
  const verParts = [
    version ? String(version) : null,
    build ? `(${String(build).slice(0, 12)})` : null,
  ].filter(Boolean);
  const verLabel = verParts.join(' ');
  return html`
    <div class="older-note" role="status">
      <p>${machine} runs an older Legion, so some things are simpler here.</p>
      ${technical
        ? html`
            <p class="older-note-tech mono">
              ${verLabel ? `${verLabel} · ` : ''}Missing: ${missing.join(', ')}
            </p>
          `
        : null}
    </div>
  `;
}

export function CopyButton({ text, label = 'Copy', iconOnly = false }) {
  const [copied, setCopied] = useState(false);

  async function onCopy(e) {
    if (e) e.stopPropagation();
    try {
      await navigator.clipboard.writeText(String(text ?? ''));
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1400);
    } catch {
      // Clipboard may be unavailable in non-secure contexts; ignore silently.
    }
  }

  if (iconOnly) {
    return html`
      <button
        type="button"
        class="btn icon"
        aria-label=${copied ? 'Copied' : label}
        title=${copied ? 'Copied' : label}
        onClick=${onCopy}
      >
        <${Icon} name="copy" />
      </button>
    `;
  }

  return html`
    <button type="button" class="btn small" onClick=${onCopy}>
      ${copied ? 'Copied' : label}
    </button>
  `;
}

// In-page SVG QR code (no network requests, no inline styles).
export function QrCode({ text, label = 'Invite QR code' }) {
  const data = useMemo(() => {
    if (!text) return null;
    try {
      return qrSvgData(String(text));
    } catch {
      return null;
    }
  }, [text]);

  if (!data) return null;

  return html`
    <div class="qr-box">
      <svg
        viewBox=${`0 0 ${data.viewBoxSize} ${data.viewBoxSize}`}
        role="img"
        aria-label=${label}
      >
        <path d=${data.path} fill="currentColor" />
      </svg>
    </div>
  `;
}

// Wraps a list row so a leftward pointer swipe reveals one or more action buttons.
export function SwipeRow({ actionLabel, onAction, actions = null, disabled = false, children }) {
  const [open, setOpen] = useState(false);
  const startRef = useRef(null);
  const suppressClickRef = useRef(false);

  const resolvedActions = Array.isArray(actions) && actions.length > 0
    ? actions
    : actionLabel
      ? [{ label: actionLabel, onAction, tone: 'danger' }]
      : [];

  function onPointerDown(e) {
    if (disabled || resolvedActions.length === 0 || e.button > 0) return;
    startRef.current = { x: e.clientX, y: e.clientY, id: e.pointerId };
  }

  function onPointerUp(e) {
    const start = startRef.current;
    startRef.current = null;
    if (!start || start.id !== e.pointerId) return;
    const dx = e.clientX - start.x;
    const dy = e.clientY - start.y;
    const decision = classifyRowSwipe({ dx, dy, currentlyOpen: open });
    if (decision === 'reveal') {
      e.stopPropagation();
      suppressClickRef.current = true;
      window.setTimeout(() => {
        suppressClickRef.current = false;
      }, 0);
      setOpen(true);
    } else if (decision === 'close') {
      e.stopPropagation();
      suppressClickRef.current = true;
      window.setTimeout(() => {
        suppressClickRef.current = false;
      }, 0);
      setOpen(false);
    }
  }

  function onPointerCancel() {
    startRef.current = null;
  }

  function onClickCapture(e) {
    if (e.target?.closest?.('.swipe-actions')) return;
    if (suppressClickRef.current) {
      suppressClickRef.current = false;
      e.preventDefault();
      e.stopPropagation();
    }
  }

  return html`
    <div
      class="swipe-row"
      data-no-swipe="true"
      onPointerDown=${onPointerDown}
      onPointerUp=${onPointerUp}
      onPointerCancel=${onPointerCancel}
      onClickCapture=${onClickCapture}
    >
      ${children}
      ${open && !disabled && resolvedActions.length > 0
        ? html`
            <div class="swipe-actions">
              ${resolvedActions.map((act) => {
                const cls = [
                  'swipe-action',
                  act.tone === 'accent' ? 'accent' : act.tone === 'neutral' ? 'neutral' : '',
                ]
                  .filter(Boolean)
                  .join(' ');
                return html`
                  <button
                    key=${act.label}
                    type="button"
                    class=${cls}
                    onClick=${(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      setOpen(false);
                      if (act.onAction) act.onAction();
                    }}
                  >
                    ${act.label}
                  </button>
                `;
              })}
            </div>
          `
        : null}
    </div>
  `;
}

// ── Menu ─────────────────────────────────────────────────────────────────────────────────────

const MENU_GAP = 6;
const MENU_EDGE = 8;

// Puts an open menu beside its anchor: below it, or above where there is no room, never past an
// edge. Only the wide popover reads these properties; on a phone the menu is a sheet.
function placeMenu(dialog, anchor, align) {
  const at =
    typeof anchor?.getBoundingClientRect === 'function'
      ? anchor.getBoundingClientRect()
      : { left: anchor?.x ?? 0, right: anchor?.x ?? 0, top: anchor?.y ?? 0, bottom: anchor?.y ?? 0 };
  const gap = at.top === at.bottom ? 0 : MENU_GAP;
  const width = dialog.offsetWidth;
  const height = dialog.offsetHeight;
  const clamp = (v, size, room) => Math.max(MENU_EDGE, Math.min(v, room - size - MENU_EDGE));
  const below = at.bottom + gap;
  const above = at.top - gap - height;
  const fitsBelow = below + height <= window.innerHeight - MENU_EDGE;
  const up = !fitsBelow && above >= MENU_EDGE;
  const x = clamp(align === 'start' ? at.left : at.right - width, width, window.innerWidth);
  const y = clamp(up ? above : below, height, window.innerHeight);
  const set = (name, value) => dialog.style.setProperty(name, `${Math.round(value)}px`);
  set('--menu-x', x);
  set('--menu-y', y);
  set('--menu-ox', Math.max(0, Math.min(width, (at.left + at.right) / 2 - x)));
  set('--menu-oy', up ? height : 0);
}

/**
 * An open menu: a popover beside `anchor` (an element, or `{ x, y }` for a right click) in a wide
 * window, and a sheet from the bottom edge on a phone. Arrow keys, Home, End, and typing a name move
 * through it; Escape, Tab, Back, and a press outside close it and focus goes back where it was.
 *
 * `items` is a list of `{ label, onSelect }` or `{ label, href }`, each with an optional `icon`,
 * `hint` (a second, quieter line), `checked` (true or false makes it one of a set of choices, or
 * with `toggle` a setting of its own), `danger`, and `disabled`. `{ heading }` names the items after it, `'-'` leaves a gap, and a falsy
 * entry is skipped, so a caller can write `canRemove && { … }`.
 */
export function MenuPopup({ anchor, label, items, align = 'end', onClose }) {
  const ref = useRef(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const typed = useRef({ text: '', at: 0 });
  // Android's Back gesture goes through the page's history, so an open menu takes one entry there.
  const guard = useRef(false);

  useLayoutEffect(() => {
    const dialog = ref.current;
    dialog.showModal();
    placeMenu(dialog, anchor, align);
    const first =
      dialog.querySelector('[aria-checked="true"]:not([disabled])') ||
      dialog.querySelector('.menu-item:not([disabled])');
    (first || dialog).focus();
    const close = () => onCloseRef.current();
    const onBack = (e) => {
      if (guard.current) {
        guard.current = false;
        e.stopImmediatePropagation();
      }
      close();
    };
    if (window.__LEGION_ANDROID__) {
      window.history.pushState({ ...window.history.state, legionMenu: true }, '');
      guard.current = true;
    }
    window.addEventListener('popstate', onBack, true);
    window.addEventListener('resize', close);
    return () => {
      window.removeEventListener('popstate', onBack, true);
      window.removeEventListener('resize', close);
      if (dialog.open) dialog.close();
      const back = typeof anchor?.focus === 'function' ? anchor : null;
      // `close()` gives focus back by itself, except where a press never focused the button.
      if (back && (!document.activeElement || document.activeElement === document.body)) back.focus();
    };
  }, []);

  // Takes the menu's history entry away again before anything else may navigate.
  function leave(then) {
    const finish = () => {
      onCloseRef.current();
      if (then) then();
    };
    if (!guard.current) {
      finish();
      return;
    }
    guard.current = false;
    const onPop = (e) => {
      window.removeEventListener('popstate', onPop, true);
      e.stopImmediatePropagation();
      finish();
    };
    window.addEventListener('popstate', onPop, true);
    window.history.back();
  }

  function choices() {
    return [...ref.current.querySelectorAll('.menu-item:not([disabled])')];
  }

  function onKeyDown(e) {
    const list = choices();
    const at = list.indexOf(document.activeElement);
    let next = null;
    if (e.key === 'ArrowDown') next = list[(at + 1) % list.length];
    else if (e.key === 'ArrowUp') next = list[(at <= 0 ? list.length : at) - 1];
    else if (e.key === 'Home') next = list[0];
    else if (e.key === 'End') next = list.at(-1);
    else if (e.key === 'Escape' || e.key === 'Tab') {
      e.preventDefault();
      e.stopPropagation();
      leave();
      return;
    } else if (e.key.length === 1 && e.key !== ' ' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const now = Date.now();
      const text = (now - typed.current.at > 700 ? '' : typed.current.text) + e.key.toLowerCase();
      typed.current = { text, at: now };
      const from = text.length > 1 ? Math.max(0, at) : at + 1;
      const order = [...list.slice(from), ...list.slice(0, from)];
      next = order.find((el) => el.dataset.label.startsWith(text)) || null;
      e.stopPropagation();
      if (!next) return;
    } else {
      return;
    }
    e.preventDefault();
    e.stopPropagation();
    if (next) next.focus();
  }

  const entries = (items || []).filter(Boolean);
  const choosing = entries.some((item) => typeof item.checked === 'boolean');
  const withIcons = entries.some((item) => item.icon);

  return html`
    <dialog
      ref=${ref}
      class="menu"
      aria-label=${label}
      data-no-swipe="true"
      onKeyDown=${onKeyDown}
      onCancel=${(e) => {
        e.preventDefault();
        leave();
      }}
      onClick=${(e) => {
        e.stopPropagation();
        if (e.target === ref.current) leave();
      }}
    >
      <div class="menu-body" role="menu" aria-label=${label}>
        ${label ? html`<p class="menu-title" aria-hidden="true">${label}</p>` : null}
        ${entries.map((item, i) => {
          if (item === '-') return html`<div key=${i} class="menu-gap" role="separator"></div>`;
          if (item.heading) return html`<p key=${i} class="menu-heading">${item.heading}</p>`;
          const isChoice = typeof item.checked === 'boolean';
          const body = html`
            ${withIcons
              ? html`<span class="menu-icon">${item.icon ? html`<${Icon} name=${item.icon} />` : null}</span>`
              : null}
            <span class="menu-text">
              <span>${item.label}</span>
              ${item.hint ? html`<small>${item.hint}</small>` : null}
            </span>
            ${choosing
              ? html`<span class="menu-check">${item.checked ? html`<${Icon} name="check" />` : null}</span>`
              : null}
          `;
          const shared = {
            key: item.key ?? item.label,
            class: item.danger ? 'menu-item danger' : 'menu-item',
            role: !isChoice ? 'menuitem' : item.toggle ? 'menuitemcheckbox' : 'menuitemradio',
            'aria-checked': isChoice ? String(item.checked) : undefined,
            'data-label': String(item.label).toLowerCase(),
            tabIndex: -1,
          };
          if (item.href && !item.disabled) {
            return html`
              <a
                ...${shared}
                href=${item.href}
                onClick=${(e) => {
                  if (!guard.current) {
                    onCloseRef.current();
                    return;
                  }
                  e.preventDefault();
                  leave(() => {
                    window.location.href = item.href;
                  });
                }}
              >
                ${body}
              </a>
            `;
          }
          return html`
            <button
              ...${shared}
              type="button"
              disabled=${Boolean(item.disabled)}
              onClick=${() => leave(item.onSelect)}
            >
              ${body}
            </button>
          `;
        })}
      </div>
    </dialog>
  `;
}

/**
 * A button that opens a menu (see `MenuPopup` for `items`). By default it is the "more" icon; pass
 * children for a worded button. `label` names both the button and the menu.
 */
export function Menu({
  label,
  items,
  align = 'end',
  icon = 'more',
  className = '',
  children = null,
  onOpenChange = null,
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef(null);
  const worded = children != null && !(Array.isArray(children) && children.length === 0);

  function show(next) {
    setOpen(next);
    if (onOpenChange) onOpenChange(next);
  }

  return html`
    <button
      ref=${ref}
      type="button"
      class=${className || (worded ? 'btn' : 'btn icon')}
      aria-label=${worded ? undefined : label}
      title=${worded ? undefined : label}
      aria-haspopup="menu"
      aria-expanded=${open ? 'true' : 'false'}
      onClick=${(e) => {
        e.stopPropagation();
        show(true);
      }}
      onKeyDown=${(e) => {
        if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
        e.preventDefault();
        e.stopPropagation();
        show(true);
      }}
    >
      ${worded ? children : html`<${Icon} name=${icon} />`}
    </button>
    ${open
      ? html`<${MenuPopup} anchor=${ref.current} label=${label} items=${items} align=${align} onClose=${() => show(false)} />`
      : null}
  `;
}

// Keep the distinguishing suffix visible when a host name needs an ellipsis.
export function MachineName({ name }) {
  const chars = Array.from(name);
  if (chars.length <= 10) return name;
  return html`
    <bdi class="host-name" title=${name}><span>${chars.slice(0, -5).join('')}</span>${chars.slice(-5).join('')}</bdi>
  `;
}

let sheetSequence = 0;

export function Sheet({ title, onClose, children, className = '' }) {
  const sheetRef = useRef(null);
  const [titleId] = useState(() => `sheet-title-${++sheetSequence}`);
  // The latest onClose, so a parent that re-renders (a screen refreshing underneath) never moves
  // focus back to the sheet.
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useLayoutEffect(() => {
    const prev = document.activeElement;
    if (sheetRef.current) {
      sheetRef.current.focus();
    }
    const onKey = (e) => {
      const sheet = sheetRef.current;
      if (e.defaultPrevented || !sheet || (e.key !== 'Tab' && e.key !== 'Escape')) return;
      // A focused action can disappear after a request. Keep the top sheet in charge
      // even when the browser has moved focus back to the document body.
      const dialogs = document.querySelectorAll('.sheet[aria-modal="true"], dialog[open]');
      if (dialogs[dialogs.length - 1] !== sheet) return;
      if (e.key === 'Tab') {
        const controls = [...sheet.querySelectorAll('a[href],button,input,textarea,select,summary,[tabindex]')]
          .filter((el) => el.tabIndex >= 0 && !el.matches(':disabled') && el.getClientRects().length);
        const first = controls[0] || sheet;
        const last = controls.at(-1) || sheet;
        if (e.target !== sheet && sheet.contains(e.target) && !controls.includes(e.target)) {
          // A dry-run result is focused for reading, outside the tab order. Start
          // at the first control in either direction, never at the destructive action.
          e.preventDefault();
          first.focus();
        } else if (e.target === sheet || !sheet.contains(e.target) || e.target === (e.shiftKey ? first : last)) {
          e.preventDefault();
          (e.shiftKey ? last : first).focus();
        }
      } else if (e.key === 'Escape') {
        e.preventDefault();
        onCloseRef.current();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prev && typeof prev.focus === 'function') {
        prev.focus();
      }
    };
  }, []);

  function onScrimClick(e) {
    if (e.target === e.currentTarget) onCloseRef.current();
  }

  return html`
    <div class="scrim" onClick=${onScrimClick}>
      <div
        ref=${sheetRef}
        class=${className ? `sheet ${className}` : 'sheet'}
        role="dialog"
        aria-modal="true"
        aria-labelledby=${titleId}
        tabIndex="-1"
      >
        <h2 id=${titleId}>${title}</h2>
        ${children}
      </div>
    </div>
  `;
}

/**
 * Shared "Wake it and continue" sheet across every starting point.
 */
export function WakeSheet({ sheet, onConfirm, onRetry, onDismiss }) {
  if (!sheet) return null;
  const { machineName, phase, elapsedS, error, continueText } = sheet;

  if (phase === 'waking') {
    return html`
      <${Sheet} title=${`Waking ${machineName}…`} onClose=${onDismiss}>
        <p class="wake-elapsed">${formatElapsed(elapsedS || 0)}</p>
        <div class="actions">
          <button type="button" class="btn full" onClick=${onDismiss}>Stop waiting</button>
        </div>
        <p class="wake-note">The wake signal has already been sent.</p>
      <//>
    `;
  }

  if (phase === 'timeout') {
    return html`
      <${Sheet} title=${`${machineName} did not answer`} onClose=${onDismiss}>
        <p>It has been 3 minutes. It may need longer to start, or waking it may not be working.</p>
        <div class="actions">
          <button type="button" class="btn" onClick=${onDismiss}>Not now</button>
          <button type="button" class="btn primary full" onClick=${onRetry}>Try again</button>
        </div>
      <//>
    `;
  }

  if (phase === 'error') {
    return html`
      <${Sheet} title=${`Could not wake ${machineName}`} onClose=${onDismiss}>
        <${Notice} error=${error} />
        <div class="actions">
          <button type="button" class="btn" onClick=${onDismiss}>Not now</button>
          <button type="button" class="btn primary full" onClick=${onRetry}>Try again</button>
        </div>
      <//>
    `;
  }

  return html`
    <${Sheet} title=${`${machineName} is off.`} onClose=${onDismiss}>
      ${continueText ? html`<p class="wake-then">${continueText}</p>` : null}
      <div class="actions">
        <button type="button" class="btn" onClick=${onDismiss}>Not now</button>
        <button type="button" class="btn primary full" onClick=${onConfirm}>
          Wake it and continue
        </button>
      </div>
    <//>
  `;
}

function ResultNode({ node }) {
  if (!node) return null;
  if (node.kind === 'scalar') return html`<span>${node.text}</span>`;
  if (node.kind === 'empty-array') return html`<span class="dim">none</span>`;
  if (node.kind === 'empty-object') return html`<span class="dim">empty</span>`;
  if (node.kind === 'scalar-array') {
    return html`<span>${node.items.join(', ')}</span>`;
  }
  if (node.kind === 'object-array') {
    return html`
      <div class="kv-nested">
        ${node.items.map(
          (item, i) => html`
            <div key=${i} class="kv-item">
              <${ResultNode} node=${item} />
            </div>
          `,
        )}
      </div>
    `;
  }
  if (node.kind === 'object') {
    return html`
      <dl class="kv">
        ${node.entries.map(
          ({ key, node: child }) => html`
            <dt key=${`dt-${key}`}>${key}</dt>
            <dd key=${`dd-${key}`}><${ResultNode} node=${child} /></dd>
          `,
        )}
      </dl>
    `;
  }
  return null;
}

export function ResultView({ value, title = 'Result' }) {
  const [raw, setRaw] = useState(false);
  if (value === undefined || value === null) return null;
  const jsonText = JSON.stringify(value, null, 2);
  const fanned = isFanOut(value);

  return html`
    <div>
      <div class="result-head">
        <p class="label">${title}</p>
        <div class="result-tools">
          <button
            type="button"
            class="btn small quiet"
            onClick=${() => setRaw((v) => !v)}
          >
            ${raw ? 'Readable' : 'Raw JSON'}
          </button>
          <${CopyButton} text=${jsonText} label="Copy" />
        </div>
      </div>

      ${raw
        ? html`<pre class="out wrap">${jsonText}</pre>`
        : fanned
          ? fanOutEntries(value).map(
              (entry) => html`
                <div key=${entry.machine}>
                  <p class="label">${entry.machine}</p>
                  ${entry.ok
                    ? html`<div class="list"><${ResultNode} node=${classifyResult(entry.value)} /></div>`
                    : html`<${Notice} error=${entry.error} />`}
                </div>
              `,
            )
          : html`<div class="list"><${ResultNode} node=${classifyResult(value)} /></div>`}
    </div>
  `;
}
