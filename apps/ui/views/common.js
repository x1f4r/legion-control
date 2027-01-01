// Shared UI primitives: meters, notices, waiting and empty states, buttons that copy or ask twice,
// output panes, swipe rows, menus, sheets, and the result viewer.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { formatErrorForDisplay } from '../lib/errors.js';
import { clampPct, cleanOutput, formatElapsed, meterLevel, tokenizeCode } from '../lib/format.js';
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

// Recent activity as a line: 0 to 100 percent upwards, newest at the right edge with a dot. Time
// nobody saw (before the first sample, a pause, a machine that stopped answering) is dotted along
// the floor, so a line is always something that was measured. The path is redrawn on each sample;
// only the dot eases.
export function Trace({ samples, amber = false, windowMs = TRACE_WINDOW_MS, stepMs, nowMs = null }) {
  const dotRef = useRef(null);
  const geo = buildTraceGeometry(samples, { width: 100, height: 28, windowMs, stepMs, nowMs });
  useLayoutEffect(() => {
    if (!dotRef.current || geo.dotY == null) return;
    dotRef.current.style.setProperty('--x', String(geo.dotX));
    dotRef.current.style.setProperty('--y', String((geo.dotY / 28) * 100));
  }, [geo.dotX, geo.dotY]);
  useAfterFirstPaint(() => {
    if (dotRef.current) dotRef.current.classList.add('ease');
  });
  return html`
    <span class=${amber ? 'trace warn' : 'trace'} aria-hidden="true">
      <svg viewBox="0 0 100 28" preserveAspectRatio="none" focusable="false">
        ${geo.gaps.map(([x1, x2], i) => html`<path key=${`g${i}`} class="trace-gap" d=${`M${x1},27L${x2},27`} />`)}
        ${geo.areas.map((d, i) => html`<path key=${`a${i}`} class="trace-area" d=${d} />`)}
        ${geo.lines.map((d, i) => html`<path key=${`l${i}`} class="trace-line" d=${d} />`)}
      </svg>
      ${geo.dotY != null ? html`<i ref=${dotRef} class="trace-dot"></i>` : null}
    </span>
  `;
}

// How far along something is (uses CSSOM for --v to stay CSP-safe). It fills before the first paint
// and slides from then on.
export function ProgressBar({ value, className = '', label = 'Progress' }) {
  const ref = useRef(null);
  const pct = clampPct(value);
  useLayoutEffect(() => {
    if (ref.current) {
      ref.current.style.setProperty('--v', String(pct));
    }
  }, [pct]);
  useAfterFirstPaint(() => {
    if (ref.current) ref.current.classList.add('ease');
  });
  const cls = ['progress', className].filter(Boolean).join(' ');
  return html`<span ref=${ref} class=${cls} role="progressbar" aria-label=${label} aria-valuenow=${pct} aria-valuemin="0" aria-valuemax="100"><i></i></span>`;
}

/**
 * The first load of a list: still bars where the rows will be, so nothing jumps when they arrive.
 * They show only after a moment, and a screen reader hears `label` only when the wait is a real one.
 */
export function Loading({ label = 'Loading', rows = 4 }) {
  const [said, setSaid] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setSaid(true), 400);
    return () => window.clearTimeout(timer);
  }, []);
  return html`
    <div class="loading">
      <p class="sr-only" role="status">${said ? label : ''}</p>
      <div aria-hidden="true">
        ${Array.from({ length: rows }, (_, i) => html`<div key=${i} class="loading-row"><i></i><i></i></div>`)}
      </div>
    </div>
  `;
}

/** An empty screen or list: what belongs here, and the one action that fills it. */
export function Empty({ title, children = null, action = null }) {
  return html`
    <div class="empty">
      <strong>${title}</strong>
      ${children ? html`<p>${children}</p>` : null}
      ${action
        ? html`
            <div class="empty-actions">
              ${action.href
                ? html`<a class="btn" href=${action.href}>${action.label}</a>`
                : html`<button type="button" class="btn" onClick=${action.onClick}>${action.label}</button>`}
            </div>
          `
        : null}
    </div>
  `;
}

/**
 * An icon button for something that cannot be taken back, in a place a thumb can hit by accident.
 * The first press turns it into its own confirmation, a red button with the word on it; the second
 * does it. Pressing anything else, Escape, or four seconds turn it back.
 */
export function ConfirmButton({ icon, label, confirmLabel = label, onConfirm }) {
  const [armedAt, setArmedAt] = useState(0);
  const ref = useRef(null);
  const armed = armedAt > 0;

  useEffect(() => {
    if (!armed) return undefined;
    const disarm = () => setArmedAt(0);
    const onPointer = (e) => {
      if (!ref.current?.contains(e.target)) disarm();
    };
    const onKey = (e) => {
      if (e.key !== 'Escape') return;
      e.preventDefault();
      e.stopPropagation();
      disarm();
    };
    const timer = window.setTimeout(disarm, 4000);
    document.addEventListener('pointerdown', onPointer, true);
    document.addEventListener('keydown', onKey, true);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('pointerdown', onPointer, true);
      document.removeEventListener('keydown', onKey, true);
    };
  }, [armed]);

  function onClick(e) {
    e.preventDefault();
    e.stopPropagation();
    if (!armed) {
      setArmedAt(Date.now());
      return;
    }
    // A double tap is one press that bounced, not a decision.
    if (Date.now() - armedAt < 300) return;
    setArmedAt(0);
    onConfirm();
  }

  return html`
    <button
      ref=${ref}
      type="button"
      class=${armed ? 'btn small danger confirm' : 'btn icon'}
      aria-label=${armed ? `${label}, press again` : label}
      title=${armed ? undefined : label}
      onClick=${onClick}
    >
      ${armed ? confirmLabel : html`<${Icon} name=${icon} />`}
    </button>
  `;
}

/**
 * What a program printed. It follows the end while output arrives, until the person scrolls up to
 * read, and `onEarlier` offers the part that was left out.
 */
export function Output({ text, label = 'Output', emptyText = 'It printed nothing.', onEarlier = null, earlierBusy = false }) {
  const ref = useRef(null);
  const following = useRef(true);
  // How the text began and how tall it was, to tell earlier output coming in above from new below.
  const last = useRef({ head: '', height: 0 });
  const shown = useMemo(() => cleanOutput(text).replace(/\n+$/, ''), [text]);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const { head, height } = last.current;
    if (following.current) el.scrollTop = el.scrollHeight;
    // The line being read stays where it is when earlier ones come in above it.
    else if (!shown.startsWith(head)) el.scrollTop += el.scrollHeight - height;
    last.current = { head: shown.slice(0, 200), height: el.scrollHeight };
  }, [shown]);

  return html`
    <section class="output" aria-label=${label}>
      <header class="output-head">
        <h3>${label}</h3>
        ${onEarlier
          ? html`
              <button type="button" class="btn small quiet" aria-busy=${earlierBusy ? 'true' : undefined} onClick=${onEarlier}>
                Show earlier
              </button>
            `
          : null}
        ${shown ? html`<${CopyButton} text=${shown} label="Copy output" iconOnly=${true} />` : null}
      </header>
      ${shown
        ? html`
            <pre
              ref=${ref}
              class="out wrap"
              tabindex="0"
              onScroll=${(e) => {
                const el = e.currentTarget;
                following.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
              }}
            >${shown}</pre>
          `
        : html`<p class="output-empty">${emptyText}</p>`}
    </section>
  `;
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
  onRetry,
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
      ${canRepair || typeof onRetry === 'function' || typeof onDismiss === 'function'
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
                : typeof onRetry === 'function'
                  ? html`<button type="button" class="btn small" onClick=${onRetry}>Try again</button>`
                  : null}
              ${typeof onDismiss === 'function'
                ? html`
                    <button type="button" class="btn small quiet" onClick=${onDismiss}>Dismiss</button>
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
              ${verLabel ? `${verLabel}. ` : ''}Missing: ${missing.join(', ')}
            </p>
          `
        : null}
    </div>
  `;
}

// A page over plain http has no clipboard of its own, and a browser may refuse it. Selecting the text
// and asking for a copy still works there.
async function writeClipboard(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const back = document.activeElement;
    const field = document.createElement('textarea');
    field.value = text;
    field.readOnly = true;
    field.className = 'sr-only';
    document.body.append(field);
    field.select();
    const done = document.execCommand('copy');
    field.remove();
    back?.focus?.({ preventScroll: true });
    return done;
  }
}

export function CopyButton({ text, label = 'Copy', iconOnly = false }) {
  const [copied, setCopied] = useState(false);

  async function onCopy(e) {
    if (e) e.stopPropagation();
    if (!(await writeClipboard(String(text ?? '')))) return;
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1400);
  }

  const said = html`<span class="sr-only" role="status">${copied ? 'Copied' : ''}</span>`;

  if (iconOnly) {
    return html`
      <button type="button" class="btn icon" aria-label=${copied ? 'Copied' : label} title=${label} onClick=${onCopy}>
        <${Icon} name=${copied ? 'check' : 'copy'} />
      </button>
      ${said}
    `;
  }

  // Both words share one cell, so the button keeps its width when it answers.
  return html`
    <button type="button" class="btn small copy" aria-label=${copied ? 'Copied' : label} onClick=${onCopy}>
      <span class=${copied ? 'copy-out' : ''} aria-hidden="true">${label}</span>
      <span class=${copied ? '' : 'copy-out'} aria-hidden="true">Copied</span>
    </button>
    ${said}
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

// Wraps a list row so dragging it left uncovers one or more actions. The row follows the finger, and
// settles open or closed when it lets go.
export function SwipeRow({ actionLabel, onAction, actions = null, disabled = false, children }) {
  const [open, setOpen] = useState(false);
  const [moving, setMoving] = useState(false);
  const rowRef = useRef(null);
  const startRef = useRef(null);
  const suppressClickRef = useRef(false);

  const resolvedActions = Array.isArray(actions) && actions.length > 0
    ? actions
    : actionLabel
      ? [{ label: actionLabel, onAction, tone: 'danger' }]
      : [];
  const usable = !disabled && resolvedActions.length > 0;
  const shown = usable && (open || moving);

  const actionsWidth = () => rowRef.current?.querySelector('.swipe-actions')?.offsetWidth || 0;
  const slide = (px) => rowRef.current?.style.setProperty('--swipe', `${Math.round(px)}px`);

  // Where the row rests: uncovered as far as its actions are wide, or closed.
  useLayoutEffect(() => {
    if (!moving) slide(shown ? -actionsWidth() : 0);
  }, [moving, shown]);

  // An open row closes when the person turns to something else, as they expect of any menu.
  useEffect(() => {
    if (!open) return undefined;
    const onPointer = (e) => {
      if (!rowRef.current?.contains(e.target)) setOpen(false);
    };
    const onKey = (e) => {
      if (e.key === 'Escape') setOpen(false);
    };
    document.addEventListener('pointerdown', onPointer, true);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('pointerdown', onPointer, true);
      document.removeEventListener('keydown', onKey);
    };
  }, [open]);

  function onPointerDown(e) {
    if (!usable || e.button > 0) return;
    startRef.current = { x: e.clientX, y: e.clientY, id: e.pointerId, dragging: false };
  }

  function onPointerMove(e) {
    const start = startRef.current;
    if (!start || start.id !== e.pointerId) return;
    const dx = e.clientX - start.x;
    const dy = e.clientY - start.y;
    if (!start.dragging) {
      if (Math.abs(dx) < 8 || Math.abs(dx) < Math.abs(dy) * 1.2 || (!open && dx > 0)) return;
      start.dragging = true;
      setMoving(true);
    }
    const width = actionsWidth();
    const at = Math.min(0, (open ? -width : 0) + dx);
    // Past the actions the row gives way less and less.
    slide(width && at < -width ? -width + (at + width) / 4 : at);
  }

  function onPointerUp(e) {
    const start = startRef.current;
    startRef.current = null;
    if (!start || start.id !== e.pointerId) return;
    setMoving(false);
    const decision = classifyRowSwipe({ dx: e.clientX - start.x, dy: e.clientY - start.y, currentlyOpen: open });
    if (decision !== 'reveal' && decision !== 'close') return;
    e.stopPropagation();
    suppressClickRef.current = true;
    window.setTimeout(() => {
      suppressClickRef.current = false;
    }, 0);
    setOpen(decision === 'reveal');
  }

  function onPointerCancel() {
    startRef.current = null;
    setMoving(false);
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
      ref=${rowRef}
      class=${moving ? 'swipe-row moving' : 'swipe-row'}
      data-no-swipe="true"
      onPointerDown=${onPointerDown}
      onPointerMove=${onPointerMove}
      onPointerUp=${onPointerUp}
      onPointerCancel=${onPointerCancel}
      onClickCapture=${onClickCapture}
    >
      ${children}
      ${shown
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

  // The press has to start on the scrim too, so that selecting text and letting go outside the sheet
  // does not close it.
  const pressedScrim = useRef(false);
  const dragRef = useRef(null);

  // On a phone the sheet hangs on its handle: pull it down and it goes.
  function onGripDown(e) {
    if (e.button > 0) return;
    dragRef.current = { y: e.clientY, at: e.timeStamp, id: e.pointerId };
    e.currentTarget.setPointerCapture?.(e.pointerId);
    sheetRef.current.classList.add('dragging');
  }

  function onGripMove(e) {
    if (dragRef.current?.id !== e.pointerId) return;
    sheetRef.current.style.setProperty('--drag', `${Math.max(0, e.clientY - dragRef.current.y)}px`);
  }

  function onGripUp(e) {
    const drag = dragRef.current;
    dragRef.current = null;
    if (drag?.id !== e.pointerId) return;
    const sheet = sheetRef.current;
    const pulled = e.clientY - drag.y;
    const speed = pulled / Math.max(1, e.timeStamp - drag.at);
    sheet.classList.remove('dragging');
    if (e.type === 'pointerup' && (pulled > sheet.offsetHeight / 3 || (pulled > 24 && speed > 0.5))) {
      onCloseRef.current();
    }
    sheet.style.setProperty('--drag', '0px');
  }

  return html`
    <div
      class="scrim"
      onPointerDown=${(e) => {
        pressedScrim.current = e.target === e.currentTarget;
      }}
      onClick=${(e) => {
        if (e.target === e.currentTarget && pressedScrim.current) onCloseRef.current();
      }}
    >
      <div
        ref=${sheetRef}
        class=${className ? `sheet ${className}` : 'sheet'}
        role="dialog"
        aria-modal="true"
        aria-labelledby=${titleId}
        tabIndex="-1"
      >
        <div
          class="sheet-grip"
          aria-hidden="true"
          onPointerDown=${onGripDown}
          onPointerMove=${onGripMove}
          onPointerUp=${onGripUp}
          onPointerCancel=${onGripUp}
        ></div>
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
        <p>The wake signal has already been sent.</p>
        <div class="actions">
          <button type="button" class="btn full" onClick=${onDismiss}>Stop waiting</button>
        </div>
      <//>
    `;
  }

  if (phase === 'timeout') {
    return html`
      <${Sheet} title=${`${machineName} did not answer`} onClose=${onDismiss}>
        <p>It may need longer than 3 minutes, or waking it may not work.</p>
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
    <${Sheet} title=${`${machineName} is off`} onClose=${onDismiss}>
      ${continueText ? html`<p>${continueText}</p>` : null}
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
