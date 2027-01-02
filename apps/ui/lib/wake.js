// Shared "Wake it and continue" coordinator (`ensureAwake`) with injectable clock.
//
// One controller backs every starting point that needs an off machine (opening its screen or
// files, sending or moving a file to or from it, running an action or a command on it).
// Two waiters for the same machine share one wake and one sheet.
//
// Work with a `key` (a command line, a tool form) waits at most once and shows where it was started.

import { machineRefused } from './activity.js';

export const WAKE_POLL_INTERVAL_MS = 3_000;
export const WAKE_TIMEOUT_MS = 180_000;
export const WAKE_ELAPSED_TICK_MS = 1_000;

const FORGETTABLE_KINDS = new Set(['screen', 'files', 'wake']);

/** Whether this device can wake `machine`. One that refuses this device is on already. */
export const mayWake = (machine, allowedSet) =>
  Boolean(machine?.canWake) && !machineRefused(machine) && (!allowedSet || allowedSet.has('power.wake'));

/**
 * Formats the plain "Then: ..." line for the wake prompt sheet from the first waiter.
 */
export function formatWakeContinueLine(waiter, machineName) {
  if (!waiter || waiter.kind === 'wake') return null;
  const rawLabel = typeof waiter.label === 'string' ? waiter.label.trim() : '';
  if (rawLabel) {
    if (/^then:/i.test(rawLabel)) return rawLabel;
    return `Then: ${rawLabel}`;
  }
  switch (waiter.kind) {
    case 'files':
      return 'Then: open its files';
    case 'transfer':
      return `Then: transfer files with ${machineName}`;
    case 'command':
      return `Then: run command on ${machineName}`;
    case 'action':
      return `Then: run action on ${machineName}`;
    case 'screen':
    default:
      return `Then: open ${machineName}`;
  }
}

function defaultClock() {
  return {
    now: () => Date.now(),
    setInterval: (fn, ms) => setInterval(fn, ms),
    clearInterval: (id) => clearInterval(id),
  };
}

let defaultController = null;
let leaveDefault = null;
// Who shows the work of a key: key -> Set of redraws.
const watchers = new Map();

/**
 * Registers the active UI wake controller so any module can import `ensureAwake(machine, opts)`.
 */
export function setDefaultWakeController(controller) {
  leaveDefault?.();
  defaultController = controller || null;
  const redraw = () => watchers.forEach((fns) => fns.forEach((fn) => fn()));
  leaveDefault = defaultController?.subscribe?.(redraw) || null;
  redraw();
}

/** The work of `key` that waits for a machine, or null: `{ machineName, kind, form }`. */
export const waitingWork = (key) => defaultController?.waitingWork(key) || null;

/** Calls off the work of `key`. It will not run. */
export const cancelWork = (key) => defaultController?.cancel(key);

/** Calls `redraw` when something changed for the work of `key`, which is then in sight. */
export function watchWork(key, redraw) {
  if (!watchers.has(key)) watchers.set(key, new Set());
  watchers.get(key).add(redraw);
  return () => {
    const fns = watchers.get(key);
    fns?.delete(redraw);
    if (fns?.size === 0) watchers.delete(key);
  };
}

/** Whether the command line or form of `key` is on the screen. */
export const isWatched = (key) => watchers.has(key);

/**
 * Ensures `machine` is awake before running `options.onContinue`, showing the shared wake sheet
 * when the machine is off, wakeable, and allowed for this device.
 */
export function ensureAwake(machine, options = {}) {
  if (!defaultController) {
    throw new Error('Wake controller is not initialized.');
  }
  return defaultController.ensureAwake(machine, options);
}

/**
 * Creates a testable wake coordinator with an injectable clock.
 */
export function createWakeController({
  link,
  getMachines = () => [],
  getLocalNode = () => null,
  getAllowedSet = () => null,
  isVisible = () => true,
  onWakeSent = null,
  onWakeTimeout = null,
  onWakeFailed = null,
  onMachineAwake = null,
  onBackgroundComplete = null,
  clock = defaultClock(),
  pollIntervalMs = WAKE_POLL_INTERVAL_MS,
  timeoutMs = WAKE_TIMEOUT_MS,
} = {}) {
  const entries = new Map();
  // Work with a key, until it runs or is called off.
  const works = new Map();
  // Machines that answered and whose waiters start in a moment.
  const answered = new Set();
  const listeners = new Set();
  let waiterSeq = 1;
  let activeSheetMachine = null;

  function emit() {
    const snap = getState();
    for (const fn of listeners) {
      try {
        fn(snap);
      } catch {
        // Ignore subscriber errors.
      }
    }
  }

  function resolveMachine(machineOrName) {
    const list = getMachines() || [];
    if (typeof machineOrName === 'string') {
      return list.find((m) => m.name === machineOrName) || { name: machineOrName, reachable: false, canWake: false };
    }
    if (machineOrName && typeof machineOrName === 'object' && machineOrName.name) {
      return list.find((m) => m.name === machineOrName.name) || machineOrName;
    }
    return null;
  }

  function pickWakeRunner(targetName) {
    const list = getMachines() || [];
    const online = list.find((m) => m.reachable && m.name !== targetName);
    return online?.name || getLocalNode() || undefined;
  }

  function stopTimers(entry) {
    if (entry.pollTimer !== null) {
      clock.clearInterval(entry.pollTimer);
      entry.pollTimer = null;
    }
    if (entry.tickTimer !== null) {
      clock.clearInterval(entry.tickTimer);
      entry.tickTimer = null;
    }
  }

  /** Nothing waits for it any more. What is still under way for it changes nothing. */
  function drop(entry) {
    entry.finished = true;
    stopTimers(entry);
    entries.delete(entry.machineName);
    showNext();
  }

  /** The sheet under the finger stays. One that comes by itself waits for it. */
  function showNext() {
    if (entries.get(activeSheetMachine)?.visible) return;
    activeSheetMachine = Array.from(entries.values()).find((e) => e.visible)?.machineName || null;
  }

  /** Ends a waiter that will not run. */
  function callOff(waiter, why) {
    if (waiter.done) return;
    waiter.done = true;
    if (waiter.key) works.delete(waiter.key);
    waiter.resolve({ awake: false, ...why });
  }

  /** Calls off everything that waits for a machine ("Stop waiting", "Not now"). */
  function stop(machineName = activeSheetMachine) {
    const entry = entries.get(machineName);
    if (!entry) return;
    drop(entry);
    for (const waiter of entry.waiters) callOff(waiter, { cancelled: true });
    emit();
  }

  /** Calls off the work of `key`, also in the moment between the answer and its start. */
  function cancel(key) {
    const waiter = works.get(key);
    if (!waiter) return;
    callOff(waiter, { cancelled: true });
    const { entry } = waiter;
    entry.waiters = entry.waiters.filter((w) => w !== waiter);
    if (!entry.finished && entry.waiters.length === 0) drop(entry);
    emit();
  }

  function waitingWork(key) {
    const waiter = works.get(key);
    return waiter && waiter.entry.phase !== 'prompt' ? waiter : null;
  }

  async function runWaiterOnce(waiter, result, hidden) {
    if (waiter.done) return;
    waiter.done = true;
    const inBackground = waiter.key ? !isWatched(waiter.key) : hidden;
    if (waiter.key) works.delete(waiter.key);
    emit();
    try {
      // `false` is work that did not start and has said so itself.
      const started =
        typeof waiter.onContinue !== 'function' ||
        (await waiter.onContinue({ woke: result.woke, inBackground })) !== false;
      if (started && inBackground && typeof onBackgroundComplete === 'function') {
        onBackgroundComplete({
          machine: waiter.machineName,
          kind: waiter.kind,
          label: waiter.label || null,
        });
      }
    } finally {
      waiter.resolve(result);
    }
  }

  async function finishAwake(entry) {
    if (entry.finished) return;
    const wasBackground = !entry.visible;
    drop(entry);
    answered.add(entry);
    emit();

    if (typeof onMachineAwake === 'function') {
      try {
        await onMachineAwake(entry.machineName);
      } catch {
        // Continue even if fleet refresh lags.
      }
    }

    answered.delete(entry);
    // None waits for another: a command may run for an hour.
    await Promise.allSettled(
      entry.waiters.map((waiter) => runWaiterOnce(waiter, { awake: true, woke: true }, wasBackground)),
    );
  }

  async function pollOnce(entry) {
    if (entry.finished || entry.phase !== 'waking' || entry.pingInFlight) return;
    entry.pingInFlight = true;
    try {
      const res = await link.call(
        'fleet.ping',
        { machines: [entry.machineName], timeout_s: 3 },
        { on: pickWakeRunner(entry.machineName) },
      );
      if (entry.finished || entry.phase !== 'waking') return;
      const results = Array.isArray(res?.results) ? res.results : [];
      const hit = results.find((r) => r.machine === entry.machineName) || results[0];
      if (hit?.reachable) {
        await finishAwake(entry);
        return;
      }
      if (clock.now() - entry.startedAt >= timeoutMs) {
        handleTimeout(entry);
      }
    } catch {
      if (!entry.finished && entry.phase === 'waking' && clock.now() - entry.startedAt >= timeoutMs) {
        handleTimeout(entry);
      }
    } finally {
      entry.pingInFlight = false;
    }
  }

  function handleTimeout(entry) {
    if (entry.finished) return;
    stopTimers(entry);
    entry.phase = 'timeout';
    entry.elapsedS = Math.floor(timeoutMs / 1000);
    entry.visible = true;
    showNext();
    if (typeof onWakeTimeout === 'function') {
      try {
        onWakeTimeout(entry.machineName);
      } catch {
        // Ignore callback errors.
      }
    }
    emit();
  }

  async function startWaking(entry) {
    if (entry.finished || entry.phase === 'waking') return;
    entry.error = null;
    entry.phase = 'waking';
    entry.startedAt = clock.now();
    entry.elapsedS = 0;
    entry.visible = true;
    activeSheetMachine = entry.machineName;
    emit();

    try {
      await link.call(
        'power.wake',
        { machine: entry.machineName },
        { on: pickWakeRunner(entry.machineName) },
      );
      if (typeof onWakeSent === 'function') {
        try {
          onWakeSent(entry.machineName);
        } catch {
          // Ignore callback errors.
        }
      }
    } catch (err) {
      if (entry.finished) {
        if (entry.left) onWakeFailed?.(entry.machineName, err);
        return;
      }
      entry.phase = 'error';
      entry.error = err;
      entry.visible = true;
      showNext();
      emit();
      return;
    }

    if (entry.finished || entry.phase !== 'waking') return;

    startEntryTimers(entry);
  }

  function startEntryTimers(entry) {
    if (entry.finished || entry.phase !== 'waking') return;
    if (!isVisible()) {
      entry.pausedHidden = true;
      stopTimers(entry);
      return;
    }
    entry.pausedHidden = false;
    if (entry.tickTimer === null) {
      entry.tickTimer = clock.setInterval(() => {
        if (entry.finished || entry.phase !== 'waking') return;
        if (!isVisible()) {
          entry.pausedHidden = true;
          stopTimers(entry);
          return;
        }
        const elapsedMs = Math.max(0, clock.now() - entry.startedAt);
        entry.elapsedS = Math.floor(elapsedMs / 1000);
        if (elapsedMs >= timeoutMs) {
          handleTimeout(entry);
          return;
        }
        emit();
      }, WAKE_ELAPSED_TICK_MS);
    }

    if (entry.pollTimer === null) {
      entry.pollTimer = clock.setInterval(() => {
        if (!isVisible()) {
          entry.pausedHidden = true;
          stopTimers(entry);
          return;
        }
        pollOnce(entry);
      }, pollIntervalMs);
    }
  }

  function onVisibilityChange() {
    if (!isVisible()) {
      for (const entry of entries.values()) {
        if (!entry.finished && entry.phase === 'waking') {
          entry.pausedHidden = true;
          stopTimers(entry);
        }
      }
      return;
    }
    for (const entry of entries.values()) {
      if (entry.finished || entry.phase !== 'waking') continue;
      const wasPaused = entry.pausedHidden || entry.pollTimer === null;
      const elapsedMs = Math.max(0, clock.now() - entry.startedAt);
      entry.elapsedS = Math.floor(elapsedMs / 1000);
      if (elapsedMs >= timeoutMs) {
        // Nobody asked while this was hidden, so it may be on by now.
        pollOnce(entry);
        continue;
      }
      startEntryTimers(entry);
      if (wasPaused) {
        emit();
        pollOnce(entry);
      }
    }
  }

  /**
   * Ensures `machine` is awake. If already reachable, runs `onContinue` immediately.
   * If off and wakeable (and allowed), opens or joins the shared wake sheet for that machine.
   */
  async function ensureAwakeImpl(machineOrName, options = {}) {
    const machine = resolveMachine(machineOrName);
    if (!machine?.name) {
      return { awake: false, canWake: false };
    }

    const kind = options.kind || 'screen';
    const forgettable =
      typeof options.forgettable === 'boolean' ? options.forgettable : FORGETTABLE_KINDS.has(kind);
    const onContinue = typeof options.onContinue === 'function' ? options.onContinue : null;
    const key = options.key || null;
    if (key && works.has(key)) return { awake: false, waiting: true };

    if (machine.reachable) {
      if (onContinue) {
        await onContinue({ woke: false, inBackground: false });
      }
      return { awake: true, woke: false };
    }

    if (!mayWake(machine, getAllowedSet())) {
      return { awake: false, canWake: false };
    }

    return new Promise((resolve) => {
      const waiter = {
        id: waiterSeq++,
        machineName: machine.name,
        kind,
        key,
        // What was filled in, for the form that shows this work after the person came back.
        form: options.form || null,
        label: options.label || null,
        forgettable,
        onContinue,
        resolve,
        done: false,
        entry: null,
      };
      if (key) works.set(key, waiter);

      const existing = entries.get(machine.name);
      if (existing && !existing.finished) {
        existing.waiters.push(waiter);
        waiter.entry = existing;
        existing.visible = true;
        activeSheetMachine = machine.name;
        if (options.immediate && existing.phase !== 'waking') {
          startWaking(existing);
        } else {
          emit();
        }
        return;
      }

      const entry = {
        machineName: machine.name,
        phase: 'prompt', // 'prompt' | 'waking' | 'timeout' | 'error'
        startedAt: null,
        elapsedS: 0,
        error: null,
        visible: true,
        finished: false,
        pingInFlight: false,
        pausedHidden: false,
        pollTimer: null,
        tickTimer: null,
        waiters: [waiter],
      };
      waiter.entry = entry;
      entries.set(machine.name, entry);
      activeSheetMachine = machine.name;
      if (options.immediate) {
        startWaking(entry);
      } else {
        emit();
      }
    });
  }

  function confirmWake(machineName = activeSheetMachine) {
    const entry = entries.get(machineName);
    if (!entry || entry.finished) return Promise.resolve();
    return startWaking(entry);
  }

  function retry(machineName = activeSheetMachine) {
    const entry = entries.get(machineName);
    if (!entry || entry.finished) return Promise.resolve();
    return startWaking(entry);
  }

  /**
   * Closes the sheet (Escape, Back, the grip). While the machine wakes up, work goes on waiting
   * and only the opening of a screen is forgotten. Otherwise this is "Not now".
   */
  function dismiss(machineName = activeSheetMachine) {
    if (entries.get(machineName)?.phase === 'waking') leaveScreen(machineName);
    else stop(machineName);
  }

  /**
   * Called when the person leaves the screen. Opening a screen or files is forgotten. Work goes on
   * waiting while the machine wakes up, and when its sheet with the bad news has not been seen yet.
   */
  function leaveScreen(targetMachine = null) {
    const seen = activeSheetMachine;
    const names = targetMachine ? [targetMachine] : Array.from(entries.keys());
    for (const name of names) {
      const entry = entries.get(name);
      if (!entry) continue;
      const over = entry.phase !== 'waking' && name === seen;
      const [gone, kept] = [[], []];
      for (const w of entry.waiters) (over || w.forgettable ? gone : kept).push(w);
      entry.waiters = kept;
      if (entry.phase === 'waking') entry.visible = false;
      if (kept.length === 0) {
        entry.left = true;
        drop(entry);
      }
      for (const w of gone) callOff(w, { forgotten: true });
    }
    if (!targetMachine) {
      for (const entry of answered) {
        for (const w of entry.waiters) if (w.forgettable) callOff(w, { forgotten: true });
      }
    }
    if (names.length > 0) {
      showNext();
      emit();
    }
  }

  function getState() {
    const active = activeSheetMachine ? entries.get(activeSheetMachine) || null : null;
    const wakingMachines = new Set();
    for (const entry of entries.values()) {
      if (entry.phase === 'waking') wakingMachines.add(entry.machineName);
    }
    const primaryWaiter = active?.waiters[0] || null;
    return {
      sheet: active && active.visible
        ? {
            machineName: active.machineName,
            phase: active.phase,
            elapsedS: active.elapsedS,
            error: active.error,
            continueText: formatWakeContinueLine(primaryWaiter, active.machineName),
            waiterCount: active.waiters.length,
          }
        : null,
      wakingMachines,
      hasWork: works.size > 0,
    };
  }

  function subscribe(fn) {
    if (typeof fn !== 'function') return () => {};
    listeners.add(fn);
    return () => listeners.delete(fn);
  }

  function dispose() {
    for (const entry of entries.values()) {
      entry.finished = true;
      stopTimers(entry);
    }
    entries.clear();
    works.clear();
    activeSheetMachine = null;
  }

  return {
    ensureAwake: ensureAwakeImpl,
    confirmWake,
    retry,
    dismiss,
    stop,
    cancel,
    waitingWork,
    leaveScreen,
    onVisibilityChange,
    getState,
    subscribe,
    dispose,
  };
}
