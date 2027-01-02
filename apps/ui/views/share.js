// Share to Legion: the screen that opens over the whole app when files are handed to it, by another
// app on Android or by dropping them on the window on a computer. It takes the held share from `link.share`, lets the person pick a machine,
// and follows the send in the device's transfer queue until it is done or needs them.

import { Icon } from '../icons.js';
import { recordRecentDestination } from '../lib/files-store.js';
import { formatPathForDisplay } from '../lib/files.js';
import { leaveEntry, openDialog } from '../lib/history.js';
import { routeHref } from '../lib/route.js';
import {
  defaultShareFolder,
  defaultShareMachine,
  deriveSendState,
  shareOrderSettled,
  isProblemKind,
  isSendingKind,
  machineSubLine,
  readShareMemory,
  rememberShareDestination,
  SHARE_WRITE_TOOL,
  shareMachineRows,
  shareSummaryLines,
  shareSummaryNotes,
  shareView,
} from '../lib/share.js';
import { followTransfers } from '../lib/transfers.js';
import { html, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Choices } from './common.js';
import { FileNameSingle } from './file-name.js';
import { say, sayLate } from './kept.js';

function storage() {
  try {
    return typeof window !== 'undefined' ? window.localStorage : null;
  } catch {
    return null;
  }
}

/** How long after a press on Send the next one still belongs to it. */
const DOUBLE_TAP_MS = 600;
const ROLES_TIMEOUT_MS = 6_000;

/** True when a share hidden while sending has since stopped on a problem the person must see. */
async function needsPerson(link, summary) {
  if (typeof link.transfers !== 'function') return false;
  try {
    const transfers = await link.transfers();
    return isProblemKind(deriveSendState({ summary, send: summary.sent, transfers }).kind);
  } catch {
    return false;
  }
}

/**
 * Mounts the share screen when this link can receive shares (the apps for Android and computers). Renders nothing
 * until a share arrives. `wakeController` is accepted for "Wake and send".
 */
export function ShareFlow(props) {
  if (!props?.link?.share) return null;
  return html`<${ShareIntake} ...${props} />`;
}

function ShareIntake({ link, machines = null, capsStore = null, technical = false, deviceNoun = 'phone' }) {
  const share = link.share;
  const [summary, setSummary] = useState(null);
  const [reading, setReading] = useState(false);
  const shownRef = useRef(null);
  const hiddenRef = useRef(new Map());
  const pendingRef = useRef(null);

  const show = useCallback((next) => {
    shownRef.current = next?.id || null;
    setSummary(next);
    setReading(false);
  }, []);

  const takePending = useCallback(
    (fromEvent) => {
      if (fromEvent && !shownRef.current) setReading(true);
      const flight = (async () => {
        const next = await share.pending();
        if (pendingRef.current !== flight) return;
        if (!next) {
          setReading(false);
          return;
        }
        // A share the person hid stays hidden, unless it has since stopped on a problem.
        const hiddenAs = hiddenRef.current.get(next.id);
        if (hiddenAs && !fromEvent) {
          setReading(false);
          const again = hiddenAs === 'sending' && next.sent ? await needsPerson(link, next) : false;
          if (!again || pendingRef.current !== flight) return;
        }
        hiddenRef.current.delete(next.id);
        show(next);
      })().catch((err) => {
        if (pendingRef.current !== flight) return;
        setReading(false);
        if (fromEvent) say('Legion could not open what you shared.', err);
      });
      pendingRef.current = flight;
    },
    [link, share, show],
  );

  // Ask once at start (a cold start's share is already waiting), whenever a share arrives, and
  // when Legion comes back to the screen.
  useEffect(() => {
    takePending(false);
    const unwatch = typeof share.watch === 'function' ? share.watch(() => takePending(true)) : () => {};
    const onVisible = () => {
      if (document.visibilityState === 'visible' && !shownRef.current) takePending(false);
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      unwatch();
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [share, takePending]);

  // A tap on a finished batch's notification opens its folder.
  useEffect(() => {
    const onOpenFiles = (ev) => {
      const machine = ev?.detail?.machine;
      const dir = ev?.detail?.dir;
      if (!machine || !dir) return;
      window.location.hash = routeHref({ section: 'files', view: 'folder', machine, path: dir });
    };
    window.addEventListener('legion:open-files', onOpenFiles);
    return () => window.removeEventListener('legion:open-files', onOpenFiles);
  }, []);

  const onClosed = useCallback((id, { hiddenAs = null } = {}) => {
    if (id && hiddenAs) hiddenRef.current.set(id, hiddenAs);
    shownRef.current = null;
    setSummary(null);
    setReading(false);
  }, []);

  if (!summary && !reading) return null;
  return html`
    <${ShareScreen}
      key=${summary?.id || 'reading'}
      link=${link}
      summary=${summary}
      machines=${machines}
      capsStore=${capsStore}
      technical=${technical}
      deviceNoun=${deviceNoun}
      onClosed=${onClosed}
    />
  `;
}

function useTransfers(link, active) {
  const [list, setList] = useState([]);
  useEffect(() => (active ? followTransfers(link, setList).stop : undefined), [link, active]);
  return list;
}

function useCapsRevision(capsStore) {
  const [rev, setRev] = useState(0);
  useEffect(() => {
    if (!capsStore || typeof capsStore.subscribe !== 'function') return undefined;
    return capsStore.subscribe(() => setRev((r) => r + 1));
  }, [capsStore]);
  return rev;
}

function ShareScreen({ link, summary, machines, capsStore, technical, deviceNoun, onClosed }) {
  const share = link.share;
  const rootRef = useRef(null);
  const headingRef = useRef(null);
  const historyRef = useRef(false);
  const closingRef = useRef(false);
  const backRef = useRef(null);
  const [memory] = useState(() => readShareMemory(storage()));
  // Null while nothing is chosen, and '' once the chosen machine turned out not to take these files.
  const [picked, setPicked] = useState(null);
  const [frozenOrder, setFrozenOrder] = useState(null);
  const [send, setSend] = useState(() => (summary?.sent ? { ...summary.sent, notifications: true } : null));
  const [choosing, setChoosing] = useState(false);
  const [cancelled, setCancelled] = useState(false);
  const [sendError, setSendError] = useState(null);
  const [busy, setBusy] = useState(false);
  const [whoami, setWhoami] = useState({});
  const [announce, setAnnounce] = useState({ text: '', assertive: false });
  // A machine that does not say what this device may do there holds up the others for a moment only.
  const [waited, setWaited] = useState(false);
  useEffect(() => {
    const timer = setTimeout(setWaited, ROLES_TIMEOUT_MS, true);
    return () => clearTimeout(timer);
  }, []);
  const recordedRef = useRef(null);
  const capsRev = useCapsRevision(capsStore);
  const transfers = useTransfers(link, Boolean(send));

  const capsFor = useCallback((name) => (capsStore && typeof capsStore.get === 'function' ? capsStore.get(name) : null), [capsStore]);
  const machineList = Array.isArray(machines) ? machines : null;
  const rows = useMemo(
    () => shareMachineRows(machineList || [], capsFor, frozenOrder),
    // capsRev re-reads each machine's role when the capabilities store learns it.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [machineList, capsFor, frozenOrder, capsRev],
  );

  // Fix the order once the first status pass ends, or as soon as a row is touched or has the focus,
  // so nothing moves under the finger.
  const settled = shareOrderSettled(machineList, waited ? () => ({ status: 'unreachable' }) : capsFor);
  const keepOrder = () => {
    if (!frozenOrder) setFrozenOrder(rows.map((r) => r.name));
  };
  useEffect(() => {
    if (settled) keepOrder();
  }, [settled]);

  // Learn each machine's role (fs.write or not) for the rows.
  useEffect(() => {
    if (!capsStore || typeof capsStore.ensure !== 'function' || !machineList) return;
    for (const m of machineList) {
      if (m?.name && !m.isLocalComputer && m.status !== 'offline') capsStore.ensure(m.name).catch(() => {});
    }
  }, [capsStore, machineList]);

  const wanted =
    picked ?? defaultShareMachine({ rows, memory, shortcutMachine: summary?.shortcutMachine || null, settled });
  const wantedRow = rows.find((r) => r.name === wanted) || null;
  const selected = wantedRow?.available ? wanted : null;
  // From here on Send names this machine, so only the person may put another one in its place.
  useLayoutEffect(() => {
    if (!wantedRow || selected === picked) return;
    setPicked(selected || '');
    if (!selected) setAnnounce({ text: `${wanted}: ${machineSubLine('unable', { deviceNoun })}`, assertive: true });
  }, [wanted, wantedRow, selected, picked, deviceNoun]);
  const target = send && !choosing ? send.machine : selected;

  // Role and allowed roots of the selected machine, for the default folder and refusal wording.
  useEffect(() => {
    if (!target || whoami[target] !== undefined || typeof link.call !== 'function') return;
    setWhoami((prev) => ({ ...prev, [target]: null }));
    link
      .call('meta.whoami', {}, { on: target })
      .then((res) => setWhoami((prev) => ({ ...prev, [target]: res || false })))
      .catch(() => setWhoami((prev) => ({ ...prev, [target]: false })));
  }, [link, target, whoami]);

  // A machine that could not say is asked again once it is back.
  const targetStatus = rows.find((r) => r.name === target)?.status;
  useEffect(() => {
    if (targetStatus === 'on') setWhoami((prev) => (prev[target] === false ? { ...prev, [target]: undefined } : prev));
  }, [targetStatus]);

  const targetWhoami = whoami[target] || null;
  const openDir = selected && selected === summary?.shortcutMachine ? summary.shortcutDir : null;
  const dir = send && !choosing ? send.dir : openDir || defaultShareFolder({ machine: selected, memory, whoami: targetWhoami });
  const targetRow = rows.find((r) => r.name === target) || null;

  // What could not go on is still paused, so Retry resumes it instead of sending anew. Once it goes
  // on in another way, as from a notification, the refusal no longer counts.
  const resumable = Boolean(send) && transfers.some((t) => t.state === 'paused' && send.ids.includes(t.id));
  useEffect(() => {
    if (sendError && send?.ids.length > 0 && !resumable) setSendError(null);
  }, [sendError, send, resumable]);

  // Which screen state applies.
  let screen;
  if (!summary) {
    screen = { kind: 'reading' };
  } else if (summary.kind !== 'files' || !(summary.count > 0)) {
    screen = { kind: 'empty', words: summary.kind !== 'files' };
  } else if (send && !choosing) {
    if (sendError && !cancelled) {
      const code = String(sendError.code || '').toLowerCase();
      screen = code === 'not_found' ? { kind: 'gone' } : { kind: 'failed', error: sendError, n: summary.count, k: 0, resumable };
    } else {
      const caps = capsFor(send.machine);
      const canWrite = caps?.known && caps.allowedSet ? caps.allowedSet.has(SHARE_WRITE_TOOL) : targetWhoami?.tools ? targetWhoami.tools.includes(SHARE_WRITE_TOOL) : null;
      screen = deriveSendState({ summary, send, transfers, targetStatus: targetRow?.status || 'on', canWrite, cancelled });
    }
  } else if (machineList && rows.length === 0) {
    screen = { kind: 'no_machines' };
  } else if (rows.length > 0 && rows.every((r) => !r.available)) {
    screen = { kind: 'no_writable' };
  } else {
    screen = { kind: 'choose' };
  }

  const firstName = summary?.items?.[0]?.name || '';
  const targetTools = target ? capsFor(target) : null;
  const view = shareView(screen, {
    machine: target || '',
    dir,
    deviceNoun,
    ownFiles: Boolean(share.ownFiles),
    mustStayOpen: Boolean(share.mustStayOpen),
    technical,
    role: targetWhoami?.role || '',
    firstName,
    unread: summary?.unread,
    folders: summary?.folders,
    notifications: send?.notifications,
    canList: !targetTools?.known || !targetTools.allowedSet || targetTools.allowedSet.has('fs.list'),
    onlyMachine: !rows.some((r) => r.available && r.name !== target),
  });
  const inStatus = Boolean(send && !choosing) || screen.kind === 'empty' || screen.kind === 'no_machines' || screen.kind === 'no_writable';

  // A successful send remembers its machine and folder, here and for Files' Send to.
  useEffect(() => {
    if (screen.kind !== 'done' || !send || recordedRef.current === send.batch) return;
    recordedRef.current = send.batch;
    rememberShareDestination(storage(), send.machine, send.dir);
    recordRecentDestination(storage(), send.machine, send.dir);
  }, [screen.kind, send]);

  // One announcement per state change; never every percent.
  const announceKey = `${screen.kind}:${view.title}`;
  useEffect(() => {
    if (screen.kind === 'choose' || screen.kind === 'reading' || !view.announce) return;
    setAnnounce({ text: view.announce, assertive: view.assertive });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [announceKey]);

  // Pause a playing video; music keeps playing.
  useEffect(() => {
    for (const video of document.querySelectorAll('video')) {
      try {
        if (!video.paused) video.pause();
      } catch {
        // A video that refuses to pause is left alone.
      }
    }
  }, []);

  const finish = useCallback(
    ({ leaveApp = false, hiddenAs = null, then = null } = {}) => {
      if (historyRef.current && !closingRef.current && window.history.state?.legionShare) {
        closingRef.current = true;
        // Navigate only once the share's history entry is gone, or Back would undo it.
        if (then) window.addEventListener('popstate', then, { once: true });
        leaveEntry();
      } else if (then) {
        then();
      }
      historyRef.current = false;
      if (leaveApp && typeof share.leave === 'function') {
        try {
          share.leave();
        } catch {
          // Staying in Legion is the fallback.
        }
      }
      onClosed(summary?.id || null, { hiddenAs });
    },
    [share, onClosed, summary],
  );

  const discard = useCallback(
    (onError = () => {}) => {
      if (summary?.id) Promise.resolve(share.discard(summary.id)).catch(onError);
    },
    [share, summary],
  );

  const doSend = useCallback(
    async (machine, folder) => {
      if (!summary?.id || !machine || busy) return;
      setBusy(true);
      setSendError(null);
      try {
        const res = await share.send({ id: summary.id, machine, dir: folder });
        setSend({
          batch: res?.batch || '',
          ids: Array.isArray(res?.ids) ? res.ids : [],
          machine,
          dir: folder,
          notifications: res?.notifications !== false,
        });
      } catch (err) {
        setSend({ batch: '', ids: [], machine, dir: folder, notifications: true });
        setSendError(err || { code: 'failed' });
      } finally {
        setChoosing(false);
        setBusy(false);
      }
    },
    [share, summary, busy],
  );

  const resumePaused = useCallback(() => {
    if (!send || typeof link.transferControl !== 'function') return;
    setSendError(null);
    const byId = new Map(transfers.map((t) => [t.id, t]));
    for (const id of send.ids) {
      if (byId.get(id)?.state === 'paused') Promise.resolve(link.transferControl(id, 'resume')).catch(setSendError);
    }
  }, [link, send, transfers]);

  const runAction = useCallback(
    (action) => {
      switch (action) {
        case 'send':
          doSend(selected, dir);
          return;
        case 'cancel': {
          // What has arrived stays there, and is said. How much of a folder that is, shows at its end.
          const begun = screen.k > 0 || (screen.sentBytes > 0 && summary.items.some((item) => item.folder));
          const unfinished = isSendingKind(screen.kind) || screen.resumable;
          const stays = unfinished && begun;
          // Otherwise files still go to the machine while the person believes they do not.
          discard((err) => {
            if (!busy && !unfinished) return;
            // The message would lie behind this screen, if it is still there.
            if (stays && rootRef.current) finish({ hiddenAs: 'sending' });
            sayLate(`Cancelling what goes to ${target}`, err);
          });
          if (stays) {
            setCancelled(true);
            return;
          }
          finish({ leaveApp: true });
          return;
        }
        case 'hide':
          finish({ leaveApp: true, hiddenAs: isSendingKind(screen.kind) ? 'sending' : 'problem' });
          return;
        case 'done':
        case 'close':
          discard();
          finish({ leaveApp: true });
          return;
        case 'show_files': {
          const href = routeHref({ section: 'files', view: 'folder', machine: send?.machine, path: send?.dir });
          discard();
          finish({
            then: () => {
              window.location.hash = href;
            },
          });
          return;
        }
        case 'retry':
          if (screen.resumable) resumePaused();
          else if (send) doSend(send.machine, send.dir);
          return;
        case 'resume':
          resumePaused();
          return;
        case 'choose_machine':
          setChoosing(true);
          setPicked('');
          return;
        case 'pair':
          discard();
          finish({ then: () => window.dispatchEvent(new CustomEvent('legion:open-pairing')) });
          return;
        default:
      }
    },
    [doSend, selected, target, dir, screen, summary, discard, send, busy, finish, resumePaused],
  );

  // Choosing another machine is a step: back from it is what went wrong with the first one.
  const again = choosing && Boolean(send);
  useLayoutEffect(() => (again ? openDialog(() => backRef.current(), { step: true }) : undefined), [again]);
  backRef.current = () => {
    if (!again) runAction(view.back);
    else if (!busy) setChoosing(false);
  };

  // One history entry, so Android Back answers: Cancel before sending, Hide while sending, Done.
  useEffect(() => {
    if (!window.history.state?.legionShare) window.history.pushState({ legionShare: true }, '');
    historyRef.current = true;
    const onPop = () => {
      if (window.history.state?.legionShare) return;
      if (closingRef.current) {
        closingRef.current = false;
        return;
      }
      if (!historyRef.current) return;
      historyRef.current = false;
      backRef.current?.();
    };
    window.addEventListener('popstate', onPop);
    return () => window.removeEventListener('popstate', onPop);
  }, []);

  const sending = isSendingKind(screen.kind);
  const sendingSince = useRef(0);
  useLayoutEffect(() => {
    // Cancel comes where Send was. A held Enter or a double tap on Send is not meant for it.
    if (sending) sendingSince.current = performance.now();
    if (sending) headingRef.current?.focus({ preventScroll: true });
  }, [sending]);

  useLayoutEffect(() => {
    // Also when the button that was pressed goes with its screen.
    if (!rootRef.current?.contains(document.activeElement)) headingRef.current?.focus({ preventScroll: true });
  }, [screen.kind]);

  // Focus stays inside; Escape is Back; Enter sends from the machine list. The window listens,
  // because a press on plain text leaves the focus with the page.
  useEffect(() => {
    const onKeyDown = (e) => {
      if (e.defaultPrevented || document.querySelector('.sheet[aria-modal="true"], dialog[open]')) return;
      const inside = Boolean(rootRef.current?.contains(e.target));
      if (e.key === 'Escape') {
        e.preventDefault();
        backRef.current?.();
        return;
      }
      if (e.key === 'Enter' && inside && screen.kind === 'choose' && !(e.target instanceof HTMLButtonElement && !e.target.closest('[role="radiogroup"]'))) {
        e.preventDefault();
        // A press on a machine that cannot take files focuses it, but another one is chosen.
        if (e.target.getAttribute('role') !== 'radio' || e.target.getAttribute('aria-checked') === 'true') runAction('send');
        return;
      }
      if (e.key !== 'Tab' || !rootRef.current) return;
      const focusables = [...rootRef.current.querySelectorAll('button:not([disabled]), [tabindex="0"], [tabindex="-1"].share-title')].filter(
        (el) => el.offsetParent !== null || el === document.activeElement,
      );
      if (focusables.length === 0) return;
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      if (e.shiftKey && (document.activeElement === first || !inside)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && (document.activeElement === last || !inside)) {
        e.preventDefault();
        first.focus();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [screen.kind, runAction]);

  const lines = shareSummaryLines(summary);
  const notes = screen.kind === 'empty' ? [] : shareSummaryNotes(summary);

  return html`
    <div class="share-layer">
      <div
        ref=${rootRef}
        class="share"
        role="dialog"
        aria-modal="true"
        aria-labelledby="share-title"
        data-state=${screen.kind}
      >
        <header class="share-head">
          <button type="button" class="btn icon" aria-label=${again ? 'Back' : view.closeLabel} onClick=${() => backRef.current?.()}>
            <${Icon} name="back" />
          </button>
          <h1 id="share-title" class="share-title" tabindex="-1" ref=${headingRef}>Send to a machine</h1>
        </header>
        <div class="share-body">
          <${ShareSummary} lines=${lines} />
          ${notes.map((note) => html`<p class="share-note">${note}</p>`)}
          ${screen.kind === 'reading'
            ? null
            : inStatus
            ? html`<${StatusCard} kind=${screen.kind} view=${view} technical=${technical} />`
            : html`
                <${MachinePicker}
                  rows=${rows}
                  settled=${Boolean(frozenOrder)}
                  selected=${selected}
                  loading=${!machineList}
                  deviceNoun=${deviceNoun}
                  onPick=${setPicked}
                  onTouch=${keepOrder}
                />
                <${FolderRow} dir=${dir} technical=${technical} />
              `}
        </div>
        ${view.bar.length > 0
          ? html`
              <footer class="share-bar">
                ${view.bar.map(
                  (b) => html`
                    <button
                      type="button"
                      key=${b.action}
                      class=${['btn', b.primary ? 'primary' : ''].filter(Boolean).join(' ')}
                      disabled=${Boolean(b.disabled || (busy && (b.action === 'send' || b.action === 'retry')))}
                      onClick=${() => {
                        if (b.action === 'cancel' && sending && performance.now() - sendingSince.current < DOUBLE_TAP_MS) return;
                        runAction(b.action);
                      }}
                    >
                      <span>${b.label}</span>
                    </button>
                  `,
                )}
              </footer>
            `
          : null}
        <div class="share-live" role=${announce.assertive ? 'alert' : 'status'} aria-live=${announce.assertive ? 'assertive' : 'polite'}>
          ${announce.text}
        </div>
      </div>
    </div>
  `;
}

function ShareSummary({ lines }) {
  const nameRef = useRef(null);
  const measureRef = useRef(null);
  // The name slot is as wide as the whole name and shrinks only when the row is too narrow, so
  // " and 2 more" follows the name and the middle cut never feeds back into its own width.
  useLayoutEffect(() => {
    const el = measureRef.current;
    if (!el || !nameRef.current) return undefined;
    const apply = () => {
      const row = nameRef.current;
      const w = el.getBoundingClientRect().width;
      if (!row || !(w > 0)) return;
      row.style.setProperty('--name-w', `${Math.ceil(w) + 2}px`);
      // With large text, or when the cut would leave a few letters, "and 2 more" moves under the
      // name instead of cutting it.
      const more = row.querySelector('.share-more')?.getBoundingClientRect().width || 0;
      const room = row.getBoundingClientRect().width - more;
      const large = parseFloat(getComputedStyle(row).fontSize) >= 20;
      row.toggleAttribute('data-wrap', more > 0 && room < w && (large || room < 120));
    };
    apply();
    if (typeof ResizeObserver !== 'function') return undefined;
    const ro = new ResizeObserver(apply);
    ro.observe(el);
    ro.observe(nameRef.current);
    return () => ro.disconnect();
  }, [lines?.name, lines?.more]);
  if (!lines) return html`<div class="share-summary" aria-hidden="true"></div>`;
  return html`
    <div class="share-summary">
      <span class="share-kind" aria-hidden="true">
        ${lines.icon === 'link' ? html`<${Icon} name="link" />` : html`<${Icon} name=${lines.icon} />`}
      </span>
      <span class="share-summary-text">
        <span class="share-summary-name" ref=${nameRef}>
          <span class="share-measure" ref=${measureRef} aria-hidden="true">${lines.name}</span>
          ${lines.plain
            ? html`<span class="share-plain" dir="auto">${lines.name}</span>`
            : html`<${FileNameSingle} name=${lines.name} lines=${1} />`}${lines.more ? html`<span class="share-more">${lines.more.trim()}</span>` : null}
        </span>
        ${lines.sub ? html`<span class="share-summary-sub">${lines.sub}</span>` : null}
      </span>
    </div>
  `;
}

function MachinePicker({ rows, selected, settled, loading, deviceNoun, onPick, onTouch }) {
  return html`
    <h2 class="label share-label" id="share-to">To</h2>
    ${loading && rows.length === 0
      ? html`
          <div class="list share-machines">
            <div class="share-machine placeholder" aria-hidden="true"><span class="share-machine-text"><span class="share-machine-sub">Checking…</span></span></div>
          </div>
        `
      : html`
          <${Choices}
            className="list share-machines"
            aria-labelledby="share-to"
            data-settled=${settled ? '1' : undefined}
            value=${selected}
            onChange=${onPick}
            onPointerDown=${onTouch}
            onFocusCapture=${onTouch}
            options=${rows.map((row) => {
              const sub = machineSubLine(row.status, { deviceNoun });
              const dot = row.dot === 'on' ? 'dot' : row.dot === 'checking' ? 'dot asking' : 'dot off';
              return {
                value: row.name,
                disabled: !row.available,
                class: ['share-machine', row.name === selected ? 'checked' : '', row.available ? '' : 'unavailable'].filter(Boolean).join(' '),
                'aria-label': `${row.name}, ${sub.toLowerCase()}`,
                'data-machine': row.name,
                label: html`
                  <span class="share-machine-lead" aria-hidden="true"><span class=${`share-machine-dot ${dot}`}></span></span>
                  <span class="share-machine-text">
                    <${FileNameSingle} className="share-machine-name" name=${row.name} lines=${2} />
                    ${/* The dot says on and off. */ row.status === 'on' || row.status === 'off'
                      ? null
                      : html`<span class="share-machine-sub">${sub}</span>`}
                  </span>
                  ${row.available ? html`<span class="share-radio" aria-hidden="true"></span>` : null}
                `,
              };
            })}
          />
        `}
  `;
}

function FolderRow({ dir, technical }) {
  return html`
    <h2 class="label share-label">Folder</h2>
    <div class="list">
      <div class="share-folder">
        <span class="share-folder-icon" aria-hidden="true"><${Icon} name="files" /></span>
        <span class=${technical ? 'share-machine-name mono' : 'share-machine-name'}>${formatPathForDisplay(dir, { technical })}</span>
      </div>
    </div>
  `;
}

function ShareProgress({ progress }) {
  const ref = useRef(null);
  const pct = Math.max(0, Math.min(100, Number(progress.value) || 0));
  useEffect(() => {
    ref.current?.style.setProperty('--v', String(pct));
  }, [pct]);
  return html`
    <span
      ref=${ref}
      class=${progress.quiet ? 'share-progress quiet' : 'share-progress'}
      role="progressbar"
      aria-label="Progress"
      aria-valuemin="0"
      aria-valuemax="100"
      aria-valuenow=${Math.round(pct)}
      aria-valuetext=${progress.valueText}
    ><i></i></span>
  `;
}

function StatusCard({ kind, view, technical }) {
  return html`
    <div class=${`share-card tone-${view.tone}`} data-kind=${kind}>
      <div class=${kind === 'done' ? 'share-card-inner with-icon' : 'share-card-inner'} key=${kind}>
        ${kind === 'done'
          ? html`<span class="share-check" aria-hidden="true"><${Icon} name="check" /></span>`
          : null}
        <p class="share-card-title">${view.title}</p>
        ${view.progress ? html`<${ShareProgress} progress=${view.progress} />` : null}
        ${view.sentence
          ? html`<p class="share-card-line">${view.sentence}${technical && view.code ? html` <span class="mono dim">${view.code}</span>` : null}</p>`
          : null}
        ${view.detail ? html`<p class="share-card-detail">${view.detail}</p>` : null}
      </div>
    </div>
  `;
}
