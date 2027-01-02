// Shared UI primitives: meters, notices, waiting and empty states, buttons that copy or ask twice,
// output panes, swipe rows, menus, sheets, and the result viewer.

import { createContext, html, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { machineRefused } from '../lib/activity.js';
import { formatErrorForDisplay, isPairingError } from '../lib/errors.js';
import { isSilence } from '../lib/fleet.js';
import { openDialog } from '../lib/history.js';
import { clampPct, cleanOutput, formatElapsed, formatRelativeTime, meterLevel, shortName, tokenizeCode } from '../lib/format.js';
import { classifyRowSwipe } from '../lib/gestures.js';
import { qrSvgData } from '../lib/qr.js';
import { buildTraceGeometry, TRACE_WINDOW_MS } from '../lib/machine-monitor.js';
import { classifyResult, fanOutEntries, isFanOut } from '../lib/result.js';
import { routeHref } from '../lib/route.js';
import { cancelWork, waitingWork, watchWork } from '../lib/wake.js';
import { FileNameSingle } from './file-name.js';
import { say } from './kept.js';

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

// A wait this long is no longer a hiccup, so the screen says what it is waiting for.
const WAIT_WORDS_MS = 6000;

export function useLongWait(waiting) {
  const [long, setLong] = useState(false);
  useEffect(() => {
    setLong(false);
    if (!waiting) return undefined;
    const timer = window.setTimeout(() => setLong(true), WAIT_WORDS_MS);
    return () => window.clearTimeout(timer);
  }, [waiting]);
  return waiting && long;
}

/**
 * The first load of a list: still bars where the rows will be, so nothing jumps when they arrive.
 * They show only after a moment, and a screen reader hears `label` only when the wait is a real one.
 * After a long one everybody is told which machine, `from`, has not answered.
 */
export function Loading({ label = 'Loading', rows = 4, from = '' }) {
  const [said, setSaid] = useState(false);
  const long = useLongWait(Boolean(from));
  useEffect(() => {
    const timer = window.setTimeout(() => setSaid(true), 400);
    return () => window.clearTimeout(timer);
  }, []);
  if (useCutOff()) return html`<${CutOff} />`;
  return html`
    <div class="loading">
      <div aria-hidden="true">
        ${Array.from({ length: rows }, (_, i) => html`<div key=${i} class="loading-row"><i></i><i></i></div>`)}
      </div>
      <p class=${long ? 'sheet-note' : 'sr-only'} role="status">${long ? `Waiting for ${from}…` : said ? label : ''}</p>
    </div>
  `;
}

/**
 * Set by app.js while this device reaches no machine at all: what asks them again. Then the app says so
 * once, and no screen repeats it for what it could not read. Null otherwise, and in a sheet, which
 * covers where it is said.
 */
export const CutOffContext = createContext();
export const useCutOff = () => useContext(CutOffContext) || null;

/** Asks again, and shows that it does for as long as `onAsk` takes. */
function TryAgain({ onAsk }) {
  const [busy, setBusy] = useState(false);
  const alive = useRef(true);
  useEffect(() => () => {
    alive.current = false;
  }, []);
  async function onClick() {
    setBusy(true);
    try {
      await onAsk();
    } finally {
      if (alive.current) setBusy(false);
    }
  }
  return html`<button type="button" class="btn small" disabled=${busy} aria-busy=${busy ? 'true' : undefined} onClick=${onClick}>Try again</button>`;
}

/** Says that no machine can be reached: in place of what a screen has nothing of, or else as a bar below it. */
export function CutOff({ bar = false }) {
  const ask = useCutOff();
  return html`
    <div class=${bar ? 'cut-bar' : 'empty cut-off'} role="status">
      <strong>No machine can be reached right now.</strong>
      <${TryAgain} onAsk=${ask} />
    </div>
  `;
}

/** False where asking again brings the same answer. */
export const canAskAgain = (error) => error.code !== 'denied' && error.code !== 'not_found';

/**
 * While something could not be read, asks for it again, less and less often, so what was said about
 * it goes with its cause. Nothing is asked while nobody sees it, or while no machine can be reached:
 * then it is asked as soon as one can.
 */
export function useAskAgain(error, ask) {
  const asking = Boolean(error) && canAskAgain(error);
  const isSilent = asking && isSilence(error);
  const context = useContext(CutOffContext);
  const cutOff = Boolean(context);
  const held = useRef(false);
  const askRef = useRef(ask);
  askRef.current = ask;
  useEffect(() => {
    if (!asking || cutOff) {
      held.current = asking;
      return undefined;
    }
    let timer = null;
    const later = (wait) => {
      timer = window.setTimeout(() => {
        askRef.current();
        later(Math.min(wait * 2, 60_000));
      }, wait);
    };
    const start = () => {
      window.clearTimeout(timer);
      if (!document.hidden) later(5000);
    };
    if (held.current) askRef.current();
    held.current = false;
    start();
    document.addEventListener('visibilitychange', start);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', start);
    };
  }, [asking, cutOff]);
  // Whether it is that machine or this device is found out now.
  useEffect(() => {
    if (isSilent && context === null) window.dispatchEvent(new Event('legion:silent'));
  }, [isSilent]);
}

/**
 * Stands for what could not be read. `onAsk` asks without a sign of it, where that differs. `alone`:
 * the screen has nothing else.
 */
export function UnreadNotice({ error, onRetry, onAsk = onRetry, alone = false, ...rest }) {
  useAskAgain(error, onAsk);
  if (useCutOff() && isSilence(error)) return alone ? html`<${CutOff} />` : null;
  return html`<${Notice} kind=${isSilence(error) ? 'neutral' : 'bad'} ...${rest} error=${error} onRetry=${canAskAgain(error) ? onRetry : null} />`;
}

/** An empty screen or list: what belongs here, and what can be done about it, as `{ label, href | onClick, primary }`. */
export function Empty({ title = null, icon = null, children = null, action = null }) {
  const actions = [action].flat().filter(Boolean);
  return html`
    <div class="empty" role="status">
      ${icon ? html`<span class="empty-icon" aria-hidden="true"><${Icon} name=${icon} /></span>` : null}
      ${title ? html`<strong>${title}</strong>` : null}
      ${children ? html`<p>${children}</p>` : null}
      ${actions.length > 0
        ? html`
            <div class="empty-actions">
              ${actions.map(({ label, href, onClick, primary }) => {
                const look = primary ? 'btn primary' : 'btn';
                return href
                  ? html`<a key=${label} class=${look} href=${href} onClick=${onClick}><span>${label}</span></a>`
                  : html`<button key=${label} type="button" class=${look} onClick=${onClick}><span>${label}</span></button>`;
              })}
            </div>
          `
        : null}
    </div>
  `;
}

/** What stands in for anything of a machine that does not answer: why, and how to change that. */
export function MachineAway({ machine, allowedSet, wakePending, technical = false, onEnsureAwake }) {
  const { canWake } = machine;
  const name = shortName(machine.name);
  if (useCutOff()) return html`<${CutOff} />`;
  if (machine.status === 'asking' || machine.asking) {
    if (machine.unanswered) return html`<${Empty} title=${`Can't reach ${name} right now.`} />`;
    return html`<div class="empty late" role="status">Checking ${name}…</div>`;
  }
  if (wakePending) return html`<${Empty} title=${`${name} is waking up.`}>This can take a few minutes.<//>`;
  if (machineRefused(machine)) {
    // Its reason says what helps, where it is about this device.
    if (isPairingError(machine.error)) return html`<${Notice} error=${{ ...machine.error, machine: machine.name }} technical=${technical} />`;
    return html`
      <${Empty} title=${`${name} refused this device.`} />
      ${technical ? html`<${Notice} error=${machine.error} technical=${true} />` : null}
    `;
  }
  const title = `${name} is off.`;
  const ago = machine.lastSeenAt ? formatRelativeTime(machine.lastSeenAt) : '';
  const last = ago && ago !== 'just now' ? `Last on ${ago}.` : null;
  if (!canWake) {
    const setUp = { label: 'Set up waking', href: routeHref({ section: 'actions', action: 'add-machine', item: machine.name }) };
    const canAdd = allowedSet?.has('fleet.add');
    return html`
      <${Empty} title=${title} action=${canAdd && allowedSet.has('config.read') && !machine.byHand && setUp}>
        ${last} Waking it from here is not set up.${canAdd && machine.byHand ? ` Its wake address has to be added by hand, in fleet.toml on ${shortName(machine.byHand)}.` : ''}
      <//>
    `;
  }
  if (allowedSet && !allowedSet.has('power.wake')) {
    return html`<${Empty} title=${title}>${last} This device is not allowed to wake machines.<//>`;
  }
  const wake = () => onEnsureAwake?.(machine, { kind: 'wake', immediate: true, forgettable: true });
  return html`<${Empty} title=${title} action=${{ label: `Wake ${name}`, primary: true, onClick: wake }}>${last}<//>`;
}

/**
 * An icon button for something that cannot be taken back, in a place a thumb can hit by accident.
 * The first press turns it into its own confirmation, a red button with the word on it; the second
 * does it. Pressing anything else, Escape, or four seconds turn it back.
 */
export function ConfirmButton({ icon, label, of = '', confirmLabel = label, onConfirm }) {
  const [armedAt, setArmedAt] = useState(0);
  const ref = useRef(null);
  const armed = armedAt > 0;
  const name = of ? `${label} ${of}` : label;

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
      aria-label=${armed ? `${name}, press again` : name}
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
                  ? html`<${TryAgain} onAsk=${onRetry} />`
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

/** Something that went well and is read once: one quiet line with a cross. */
export function PassingNote({ onDismiss, label = 'Dismiss', children }) {
  return html`
    <div class="update-note" role="status">
      ${children}
      <button type="button" class="update-note-dismiss" aria-label=${label} onClick=${onDismiss}>×</button>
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
export async function writeClipboard(text) {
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
    if (!(await writeClipboard(String(text ?? '')))) {
      say('Could not copy.');
      return;
    }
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
      // Let go outside the row still ends it.
      rowRef.current.setPointerCapture?.(e.pointerId);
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

/**
 * One of several, as buttons. Tab reaches the chosen one and the arrow keys choose another.
 * `options`: `{ value, label, disabled, ...attributes }`. `onPick` is for a press that also ends the choice.
 */
export function Choices({ options, value, onChange, onPick = onChange, ...group }) {
  const open = options.filter((o) => !o.disabled);
  const tabStop = open.find((o) => o.value === value) || open[0];

  function keyDown(e) {
    const right = getComputedStyle(e.currentTarget).direction === 'rtl' ? -1 : 1;
    const step = { ArrowDown: 1, ArrowRight: right, ArrowUp: -1, ArrowLeft: -right }[e.key];
    if (!step || e.altKey || e.ctrlKey || e.metaKey || open.length === 0) return;
    e.preventDefault();
    const radios = [...e.currentTarget.children];
    let at = radios.indexOf(e.target);
    do at = (at + step + options.length) % options.length;
    while (options[at].disabled);
    radios[at].focus();
    onChange(options[at].value);
  }

  return html`
    <div role="radiogroup" ...${group} onKeyDown=${keyDown}>
      ${options.map(
        ({ value: own, label, disabled = false, ...rest }) => html`
          <button
            type="button"
            role="radio"
            key=${own}
            ...${rest}
            aria-checked=${String(own === value)}
            aria-disabled=${disabled ? 'true' : undefined}
            tabindex=${tabStop?.value === own ? '0' : '-1'}
            onClick=${() => disabled || onPick(own)}
          >
            ${label}
          </button>
        `,
      )}
    </div>
  `;
}

/**
 * One of several names, in a field. `options`: `{ value, label }`. A browser cuts the end of the one that
 * is chosen, where names differ. So it is drawn over the field, and cut in its middle.
 */
export function Select({ options, value, onChange, ...field }) {
  const chosen = (options.find((o) => o.value === value) || options[0])?.label;
  return html`
    <div class="select" title=${chosen}>
      <select ...${field} value=${value} onChange=${(e) => onChange(e.currentTarget.value)}>
        ${options.map((o) => html`<option key=${o.value} value=${o.value}>${o.label}</option>`)}
      </select>
      <span aria-hidden="true"><${FileNameSingle} name=${chosen} peers=${options.map((o) => o.label)} titleOnHover=${false} /></span>
    </div>
  `;
}

// ── Menu ─────────────────────────────────────────────────────────────────────────────────────

let sheetSequence = 0;

/**
 * `entry`: whether Back closes it. False where who opens it keeps the history itself. `step`: the name
 * of what it shows in place of its first page, which Escape and Back leave with `onBack`. The button that
 * opens a step has it as `data-step`, and gets the focus back after it.
 */
export function Sheet({ title, onClose, children, className = '', entry = true, isForm = false, step = '', onBack = null }) {
  const sheetRef = useRef(null);
  const [titleId] = useState(() => `sheet-title-${++sheetSequence}`);
  // The latest onClose, so a parent that re-renders (a screen refreshing underneath) never moves
  // focus back to the sheet.
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const onBackRef = useRef(null);
  onBackRef.current = step ? onBack : null;
  const deep = Boolean(onBackRef.current);

  useLayoutEffect(() => (entry ? openDialog(() => onCloseRef.current()) : undefined), []);
  useLayoutEffect(() => (deep ? openDialog(() => onBackRef.current?.(), { step: !entry }) : undefined), [deep]);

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
        (onBackRef.current || onCloseRef.current)();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      prev?.focus?.();
      if (!prev?.disabled) return;
      // What the sheet did is still being read again. Whoever went on meanwhile stays there.
      const enabled = new MutationObserver(() => {
        enabled.disconnect();
        if (document.activeElement === document.body) prev.focus({ preventScroll: true });
      });
      enabled.observe(prev, { attributeFilter: ['disabled'] });
    };
  }, []);

  const shownStep = useRef(step);
  useLayoutEffect(() => {
    const left = shownStep.current;
    if (left === step) return;
    shownStep.current = step;
    const sheet = sheetRef.current;
    const opener = step ? null : sheet.querySelector(`[data-step="${left}"]`);
    if (!opener) sheet.scrollTop = 0;
    (opener || sheet).focus();
  }, [step]);

  // The press has to start on the scrim too, so that selecting text and letting go outside the sheet
  // does not close it. Nor does a press beside a form where something was typed: it would be lost.
  const typed = useRef(false);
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
        if (e.target === e.currentTarget && pressedScrim.current && !(isForm && typed.current)) onCloseRef.current();
      }}
    >
      <div
        ref=${sheetRef}
        class=${className ? `sheet ${className}` : 'sheet'}
        role="dialog"
        aria-modal="true"
        aria-labelledby=${titleId}
        tabIndex="-1"
        onInput=${() => { typed.current = true; }}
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
        <${CutOffContext.Provider} value=${null}>${children}<//>
      </div>
    </div>
  `;
}

/** The work of `key` that waits for a machine, or null. The screen that asks is the one that shows it. */
export function useWaitingWork(key) {
  const [, setShown] = useState(null);
  useLayoutEffect(() => {
    const redraw = () => setShown(waitingWork(key));
    redraw();
    return watchWork(key, redraw);
  }, [key]);
  return waitingWork(key);
}

/** What a command or a form says while it waits for `machine`. */
export const runsOnceOn = (machine) => `Runs when ${machine} is on, even if you leave this screen`;

/** Calls off what `form` waits with. Run is a button of its own, so that a double press misses it. */
export function callOffWork(key, form) {
  cancelWork(key);
  window.setTimeout(() => form.querySelector('[type="submit"]')?.focus({ preventScroll: true }));
}

/**
 * Shared "Wake it and continue" sheet across every starting point. Closing it leaves the work
 * waiting, "Stop waiting" calls it off.
 */
export function WakeSheet({ sheet, onConfirm, onRetry, onStop, onDismiss }) {
  if (!sheet) return null;
  const { phase, elapsedS, error, continueText } = sheet;
  const machineName = shortName(sheet.machineName);

  if (phase === 'waking') {
    return html`
      <${Sheet} title=${`Waking ${machineName}…`} onClose=${onDismiss}>
        <p class="wake-elapsed">${formatElapsed(elapsedS || 0)}</p>
        <div class="actions">
          <button type="button" class="btn full" onClick=${onStop}>Stop waiting</button>
        </div>
      <//>
    `;
  }

  if (phase === 'timeout') {
    return html`
      <${Sheet} title=${`${machineName} did not answer`} onClose=${onDismiss}>
        ${error ? html`<${Notice} error=${error} />` : html`<p>It may need longer than 3 minutes, or waking it may not work.</p>`}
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
        <h2 class="label">${title}</h2>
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
                  <h2 class="label"><${FileNameSingle} name=${entry.machine} lines=${2} /></h2>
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
