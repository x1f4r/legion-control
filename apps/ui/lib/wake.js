// Shared "Wake it and continue" coordinator (`ensureAwake`) with injectable clock.
//
// One controller backs every starting point that needs an off machine (opening its screen or
// files, sending or moving a file to or from it, running an action or a command on it).
// Two waiters for the same machine share one wake and one sheet.
//
// What waits for a machine that is still being asked is held until that is known. A sheet only
// says that a machine is off when it is.
//
// Work with a `key` (a command line, a tool form) waits at most once and shows where it was started.

import { machineRefused, machineStanding } from './activity.js';
import { ACTION_TIMEOUT_MS, callWithTimeout } from './fleet.js';

export const WAKE_POLL_INTERVAL_MS = 3_000;
export const WAKE_TIMEOUT_MS = 180_000;
export const WAKE_ELAPSED_TICK_MS = 1_000;

const FORGETTABLE_KINDS = new Set(['screen', 'files', 'wake']);

/** Whether this device can wake `machine`. One that refuses this device is on already. */
export const mayWake = (machine, allowedSet) =>
  Boolean(machine?.canWake) && !machineRefused(machine) && (!allowedSet || allowedSet.has('power.wake'));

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
    const online = list.find((m) => m.reachable && !m.unanswered && m.name !== targetName);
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

  /** Calls off the work of `key`. */
  function cancel(key) {
    const waiter = works.get(key);
    if (!waiter) return;
    callOff(waiter, { cancelled: true });
    const { entry } = waiter;
    entry.waiters = entry.waiters.filter((w) => w !== waiter);
    if (entry.waiters.length === 0) drop(entry);
    emit();
  }

  function waitingWork(key) {
    const waiter = works.get(key);
    return waiter && waiter.entry.phase !== 'prompt' ? waiter : null;
  }

  async function runWaiterOnce(waiter, leaving) {
    if (waiter.done) return;
    waiter.done = true;
    const inBackground = Boolean(waiter.key) && (leaving || !isWatched(waiter.key));
    if (waiter.key) works.delete(waiter.key);
    emit();
    try {
      // `false` is work that did not start and has said so itself.
      const started =
        typeof waiter.onContinue !== 'function' ||
        (await waiter.onContinue({ woke: true, inBackground })) !== false;
      if (started && inBackground && typeof onBackgroundComplete === 'function') {
        onBackgroundComplete({
          machine: waiter.machineName,
          kind: waiter.kind,
        });
      }
    } finally {
      waiter.resolve({ awake: true, woke: true });
    }
  }

  async function finishAwake(entry) {
    if (entry.finished) return;
    const wasOff = entry.phase !== 'checking';
    drop(entry);
    emit();
    // What was asked for starts now. What else there is to read about the machine comes after it.
    if (wasOff) onMachineAwake?.(entry.machineName);
    // A screen that opens now takes the place of the one that shows the work.
    const leaving = entry.waiters.some((w) => !w.done && (w.kind === 'screen' || w.kind === 'files'));
    // None waits for another: a command may run for an hour.
    await Promise.allSettled(entry.waiters.map((waiter) => runWaiterOnce(waiter, leaving)));
  }

  /** Whether a machine is on got known: what waits for it goes on, asks whether to wake it, or ends. */
  function onMachinesChange() {
    for (const entry of [...entries.values()]) {
      const machine = resolveMachine(entry.machineName);
      const standing = machineStanding(machine);
      if (standing === 'on') finishAwake(entry);
      else if (entry.phase !== 'checking' || standing === 'asking') continue;
      else if (standing === 'off' && mayWake(machine, getAllowedSet())) {
        if (entry.immediate) startWaking(entry);
        else {
          entry.phase = 'prompt';
          entry.visible = true;
          showNext();
          emit();
        }
      } else {
        drop(entry);
        for (const waiter of entry.waiters) callOff(waiter, { canWake: false, ...(standing === 'silent' && { silent: true }) });
        emit();
      }
    }
  }

  async function pollOnce(entry) {
    if (entry.finished || entry.phase !== 'waking' || entry.pingInFlight) return;
    entry.pingInFlight = true;
    try {
      const res = await callWithTimeout(
        link,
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
    startEntryTimers(entry);

    try {
      await callWithTimeout(
        link,
        'power.wake',
        { machine: entry.machineName },
        { on: pickWakeRunner(entry.machineName) },
        ACTION_TIMEOUT_MS,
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
      entry.error = err;
      // It may have been sent, so the machine may still come on.
      if (err?.unsure) return;
      stopTimers(entry);
      entry.phase = 'error';
      entry.visible = true;
      showNext();
      emit();
    }
  }

  function startEntryTimers(entry) {
    if (entry.finished || entry.phase !== 'waking') return;
    if (!isVisible()) {
      stopTimers(entry);
      return;
    }
    if (entry.tickTimer === null) {
      entry.tickTimer = clock.setInterval(() => {
        if (entry.finished || entry.phase !== 'waking') return;
        if (!isVisible()) {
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
        if (!entry.finished && entry.phase === 'waking') stopTimers(entry);
      }
      return;
    }
    for (const entry of entries.values()) {
      if (entry.finished || entry.phase !== 'waking') continue;
      const wasPaused = entry.pollTimer === null;
      if (wasPaused) {
        // Nobody asked while this was hidden, so it may be on by now and gets a moment to say so.
        entry.startedAt = Math.max(entry.startedAt, clock.now() - timeoutMs + 2 * pollIntervalMs);
        // A question from before may never be answered.
        entry.pingInFlight = false;
      }
      entry.elapsedS = Math.floor((clock.now() - entry.startedAt) / 1000);
      startEntryTimers(entry);
      if (wasPaused) {
        emit();
        pollOnce(entry);
      }
    }
  }

  /**
   * Ensures `machine` is awake. If already reachable, runs `onContinue` immediately. So does opening
   * one that is not known to be off: its screen says how it stands.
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

    const standing = machineStanding(machine);
    if (machine.reachable || (standing !== 'off' && (kind === 'screen' || kind === 'files'))) {
      if (onContinue) {
        await onContinue({ woke: false, inBackground: false });
      }
      return { awake: Boolean(machine.reachable), woke: false };
    }

    const isAsked = standing === 'asking';
    if (!isAsked && (standing !== 'off' || !mayWake(machine, getAllowedSet()))) {
      return { awake: false, canWake: false, ...(standing === 'silent' && { silent: true }) };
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
        if (existing.phase === 'checking') {
          existing.immediate ||= Boolean(options.immediate);
          emit();
          return;
        }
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
        phase: isAsked ? 'checking' : 'prompt', // 'checking' | 'prompt' | 'waking' | 'timeout' | 'error'
        startedAt: null,
        elapsedS: 0,
        error: null,
        visible: !isAsked,
        immediate: Boolean(options.immediate),
        finished: false,
        pingInFlight: false,
        pollTimer: null,
        tickTimer: null,
        waiters: [waiter],
      };
      waiter.entry = entry;
      entries.set(machine.name, entry);
      if (!isAsked) activeSheetMachine = machine.name;
      if (options.immediate && !isAsked) {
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
    const then = active?.waiters[0]?.label;
    return {
      sheet: active && active.visible
        ? {
            machineName: active.machineName,
            phase: active.phase,
            elapsedS: active.elapsedS,
            error: active.error,
            continueText: then ? `Then: ${then}` : null,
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
    onMachinesChange,
    onVisibilityChange,
    getState,
    subscribe,
    dispose,
  };
}
