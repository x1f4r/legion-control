// Progressive fleet loading, independent per-machine timeouts, and non-secret local cache.

import { lateError } from './call-limit.js';
import { isPairingError } from './errors.js';
import { firstSentence } from './format.js';
import {
  isLocalConnectionName,
  isPendingLocalName,
  isRealMachineName,
  PENDING_LOCAL_MACHINE_NAME,
} from './local-machine.js';

export const PING_TIMEOUT_S = 4;
export const PING_CLIENT_TIMEOUT_MS = 6_000;
export const DETAIL_TIMEOUT_MS = 5_000;
/** How long a screen waits for what it reads, and for something it has a machine do. */
export const READ_TIMEOUT_MS = 15_000;
export const ACTION_TIMEOUT_MS = 30_000;
export const MAX_CONCURRENT_PINGS = 8;
export const OFFLINE_RECHECK_MS = 2 * 60 * 1000;
/** One heard this lately may only have lost its network for a moment, and is asked every time. */
export const LATELY_MS = 10 * 60 * 1000;
/** How long fresher figures of machines already on screen wait for each other. */
export const PAINT_TOGETHER_MS = 100;

function makeTimeoutError(timeoutMs, machine) {
  const secs = Math.max(1, Math.round(timeoutMs / 1000));
  return {
    code: 'unreachable',
    message: `Timed out waiting for ${machine || 'machine'} after ${secs} s.`,
    hint: null,
    machine: machine || null,
  };
}

/** Whether a call ended without any word from a machine. Any other error is an answer. */
export const isSilence = (err) => !err?.code || ['unreachable', 'timeout', 'cancelled'].includes(err.code);

/** Whether a machine is on as far as anyone heard: one that was on and is not heard any more is not. */
export const isOn = (m) => Boolean(m?.reachable) && !m.unanswered;

/** The class of the dot that stands for a machine. */
export function machineDot(m) {
  if (isOn(m)) return m.busy ? 'dot busy' : 'dot';
  return (m?.asking || m?.status === 'asking') && !m.unanswered ? 'dot asking' : 'dot off';
}

/**
 * Calls a tool with an independent client-side timeout while respecting a parent AbortSignal.
 */
export async function callWithTimeout(link, tool, args, options = {}, timeoutMs = DETAIL_TIMEOUT_MS) {
  const parentSignal = options?.signal;
  if (parentSignal?.aborted) {
    throw {
      code: 'cancelled',
      message: 'The call was cancelled.',
      hint: null,
      machine: options?.on || null,
    };
  }

  const ctrl = new AbortController();
  let timedOut = false;

  function onParentAbort() {
    ctrl.abort();
  }
  if (parentSignal) {
    parentSignal.addEventListener('abort', onParentAbort, { once: true });
  }

  const timer =
    timeoutMs > 0
      ? setTimeout(() => {
          timedOut = true;
          ctrl.abort();
        }, timeoutMs)
      : null;

  try {
    return await link.call(tool, args, { ...options, signal: ctrl.signal });
  } catch (err) {
    if (timedOut) {
      throw lateError(tool, args, makeTimeoutError(timeoutMs, typeof options?.on === 'string' ? options.on : null));
    }
    throw err;
  } finally {
    if (timer !== null) clearTimeout(timer);
    if (parentSignal) parentSignal.removeEventListener('abort', onParentAbort);
  }
}

export function sortMachines(machines) {
  const rank = (m) => {
    if (m.isLocalComputer) return 0;
    if (m.thisNode) return 1;
    if (m.status === 'answering' || m.reachable) return 2;
    if (m.status === 'asking' || m.asking) return 3;
    return 4;
  };
  return [...machines].sort((a, b) => {
    const ra = rank(a);
    const rb = rank(b);
    if (ra !== rb) return ra - rb;
    return a.name < b.name ? -1 : a.name > b.name ? 1 : 0;
  });
}

/**
 * The machine a wide window shows beside its list until one is opened, as `{ name, settled }`. `held`
 * is the one it shows now: that one stays while it is listed, unless it turned out to be off before
 * it ever answered.
 */
export function pickShown(machines, held = null) {
  const isAsked = (m) => !m.reachable && (m.status === 'asking' || Boolean(m.asking));
  const kept = held ? machines.find((m) => m.name === held.name) : null;
  if (kept && (held.settled || kept.reachable || isAsked(kept))) {
    return { name: kept.name, settled: held.settled || !isAsked(kept) };
  }
  const next =
    machines.find((m) => m.thisNode && (m.reachable || isAsked(m))) || machines.find((m) => m.reachable) || machines[0];
  return next ? { name: next.name, settled: !isAsked(next) } : null;
}

export function collectRunningJobs(machines) {
  const jobs = [];
  for (const m of machines) {
    if (!m.reachable || !Array.isArray(m.jobs)) continue;
    for (const job of m.jobs) {
      jobs.push({ ...job, machine: m.name });
    }
  }
  jobs.sort((a, b) => String(b.created || '').localeCompare(String(a.created || '')));
  return jobs;
}

/**
 * Strips a fleet snapshot down to non-secret machine metadata safe to store in localStorage.
 */
export function serializeFleetCache(node, machines, now = Date.now()) {
  const safeMachines = (machines || [])
    .filter((m) => m && isRealMachineName(m.name))
    .map((m) => ({
      name: m.name,
      thisNode: Boolean(m.thisNode),
      isLocalComputer: Boolean(m.isLocalComputer),
      os: m.os || null,
      arch: m.arch || null,
      system: m.system || null,
      version: m.version || null,
      build: m.build || null,
      canWake: Boolean(m.canWake),
      byHand: m.byHand || '',
      reachable: Boolean(m.reachable),
      lastSeenAt: typeof m.lastSeenAt === 'number' ? m.lastSeenAt : null,
      lastCheckedAt: typeof m.lastCheckedAt === 'number' ? m.lastCheckedAt : now,
    }));
  return {
    node: isRealMachineName(node) ? node : null,
    savedAt: now,
    machines: safeMachines,
  };
}

/**
 * Restores a cached fleet summary as an immediate initial snapshot while live checks run.
 * Machines known to be off stay calmly `offline` (never `asking…`).
 */
export function hydrateFleetCache(cached, expectedNode = null) {
  if (!cached || typeof cached !== 'object' || !Array.isArray(cached.machines)) return null;
  if (expectedNode && !isRealMachineName(expectedNode)) return null;
  if (expectedNode && cached.node && cached.node !== expectedNode) return null;
  if (cached.machines.length === 0) return null;

  const machines = cached.machines
    .filter((m) => m && isRealMachineName(m.name))
    .map((m) => {
      const wasOff = m.reachable === false && !m.thisNode;
      return {
        name: m.name,
        thisNode: Boolean(m.thisNode),
        isLocalComputer: Boolean(m.isLocalComputer),
        nodeNamePending: false,
        status: wasOff ? 'offline' : 'asking',
        reachable: false,
        asking: !wasOff,
        fromCache: true,
        reason: null,
        error: null,
        busy: false,
        busyState: null,
        busyReasons: [],
        runningJobs: 0,
        jobs: null,
        os: m.os || null,
        arch: m.arch || null,
        version: m.version || null,
        build: m.build || null,
        system: m.system || null,
        latencyMs: null,
        canWake: Boolean(m.canWake),
        byHand: m.byHand || '',
        lastSeenAt: typeof m.lastSeenAt === 'number' ? m.lastSeenAt : null,
        lastCheckedAt:
          typeof m.lastCheckedAt === 'number'
            ? m.lastCheckedAt
            : typeof cached.savedAt === 'number'
              ? cached.savedAt
              : null,
        sys: null,
      };
    });

  if (machines.length === 0) return null;
  return {
    machines: sortMachines(machines),
    runningJobs: [],
    cachedAt: typeof cached.savedAt === 'number' ? cached.savedAt : null,
    stale: true,
  };
}

function makeEntry(name, isLocal, prev, { isLocalComputer = false, nodeNamePending = false } = {}) {
  const keepLive = prev && !prev.fromCache && prev.status === 'answering';
  const keepOff = prev && prev.status === 'offline' && !isLocal;
  return {
    name,
    thisNode: isLocal,
    isLocalComputer: Boolean(isLocal && (isLocalComputer || prev?.isLocalComputer)),
    nodeNamePending: Boolean(isLocal && nodeNamePending),
    status: keepLive ? 'answering' : keepOff ? 'offline' : 'asking',
    reachable: keepLive ? true : false,
    asking: !keepLive && !keepOff,
    unanswered: !keepOff && Boolean(prev?.unanswered),
    fromCache: Boolean(prev?.fromCache && !keepLive),
    reason: keepOff ? prev.reason || null : null,
    error: keepOff ? prev.error || null : null,
    busy: keepLive ? Boolean(prev.busy) : false,
    busyState: keepLive ? prev.busyState || null : null,
    busyReasons: keepLive ? prev.busyReasons || [] : [],
    runningJobs: keepLive ? prev.runningJobs || 0 : 0,
    // Null until it said what runs there.
    jobs: keepLive ? prev.jobs || null : null,
    power: keepLive ? prev.power || null : null,
    os: prev?.os || null,
    arch: prev?.arch || null,
    version: prev?.version || null,
    build: prev?.build || null,
    system: prev?.system || null,
    latencyMs: keepLive ? prev.latencyMs ?? null : null,
    canWake: Boolean(prev?.canWake),
    byHand: prev?.byHand || '',
    lastSeenAt: typeof prev?.lastSeenAt === 'number' ? prev.lastSeenAt : null,
    lastCheckedAt: typeof prev?.lastCheckedAt === 'number' ? prev.lastCheckedAt : null,
    sys: keepLive ? prev.sys || null : null,
  };
}

async function runPool(items, concurrency, worker) {
  const queue = [...items];
  const count = Math.min(Math.max(1, concurrency), queue.length);
  const runners = [];
  for (let i = 0; i < count; i += 1) {
    runners.push(
      (async () => {
        while (queue.length > 0) {
          const item = queue.shift();
          await worker(item);
        }
      })(),
    );
  }
  await Promise.all(runners);
}

/**
 * Progressively refreshes the fleet:
 * 1. Immediately queries this node (local-only, no `on`) and `fleet.list` in parallel.
 * 2. Paints this node as soon as it answers, and lists every configured remote as `asking`.
 * 3. Sends one `fleet.ping` per remote machine in parallel; only answering machines receive
 *    per-machine `sys.info`, `job.list`, and `power.status` calls, each with its own timeout.
 *
 * A machine that may be on and was not heard is `unanswered` until it answers. When no machine
 * answers at all, it is this device that is cut off: every machine keeps its last known state, and
 * the refresh fails. In the app,
 * whose calls do not all go through one machine, the others are asked directly when the one that
 * should ask them is silent.
 *
 * `onUpdate` draws the whole interface again, and a refresh has four answers per machine. What a
 * person would see appear (a machine, whether it is on, its first figures) is passed on at once;
 * newer figures in rows that already have some are passed on together.
 */
export async function refreshFleetProgressive({
  link,
  localNode,
  isLocalComputer = false,
  nodeNamePending = false,
  initialMachines = [],
  cachedAt = null,
  signal,
  onUpdate,
  onSettled,
  onLocalNodeResolved = null,
  now = () => Date.now(),
  pingTimeoutS = PING_TIMEOUT_S,
  pingClientTimeoutMs = PING_CLIENT_TIMEOUT_MS,
  detailTimeoutMs = DETAIL_TIMEOUT_MS,
  maxConcurrentPings = MAX_CONCURRENT_PINGS,
  forceOffline = false,
  checkOffline = true,
  offlineRecheckMs = OFFLINE_RECHECK_MS,
  waking = null,
}) {
  const map = new Map();
  for (const m of initialMachines || []) {
    if (m && m.name && !isLocalConnectionName(m.name)) map.set(m.name, { ...m });
  }

  // Only the caller's flag says the selected connection is this computer: a machine stored under
  // the name `local` is another machine and keeps that name.
  let localIsDesktop = Boolean(isLocalComputer);
  let localPending = Boolean(
    nodeNamePending ||
      (localIsDesktop && isLocalConnectionName(localNode)) ||
      isPendingLocalName(localNode),
  );
  let here = localPending ? PENDING_LOCAL_MACHINE_NAME : localNode;
  let activeCachedAt = cachedAt;
  // What the caller already shows, so a refresh that finds nothing new to show draws once.
  let shown = map.size > 0 ? outline() : null;
  let paintTimer = null;
  let answers = 0;
  let hereAnswered = false;
  const asksDirectly = link?.kind === 'app';

  if (here && !map.has(here)) {
    map.set(
      here,
      makeEntry(here, true, null, {
        isLocalComputer: localIsDesktop,
        nodeNamePending: localPending,
      }),
    );
  } else if (here && map.has(here)) {
    const prev = map.get(here);
    map.set(here, {
      ...prev,
      thisNode: true,
      isLocalComputer: Boolean(localIsDesktop || prev.isLocalComputer),
      nodeNamePending: localPending,
    });
  }

  function snapshot(settled = false) {
    const machines = sortMachines(Array.from(map.values()));
    return {
      machines,
      runningJobs: collectRunningJobs(machines),
      heard: answers > 0,
      cachedAt: settled ? null : activeCachedAt,
      stale: settled ? false : Boolean(activeCachedAt),
    };
  }

  function outline() {
    let text = '';
    for (const m of map.values()) {
      text += `${m.name}\0${m.status}\0${m.reachable}\0${m.thisNode}\0${m.nodeNamePending}\0${Boolean(m.sys)}\n`;
    }
    return text;
  }

  function paint() {
    if (paintTimer !== null) {
      clearTimeout(paintTimer);
      paintTimer = null;
    }
    if (signal?.aborted || typeof onUpdate !== 'function') return;
    shown = outline();
    onUpdate(snapshot());
  }

  function emit() {
    if (shown !== outline()) paint();
    else if (paintTimer === null) paintTimer = setTimeout(() => paint(), PAINT_TOGETHER_MS);
  }

  function settleLocalName(candidate) {
    if (!localPending || !isRealMachineName(candidate)) return false;
    const realName = candidate.trim();
    const prevKey = here;
    const pendingEntry = map.get(prevKey);
    const existingReal = map.get(realName);
    if (prevKey && prevKey !== realName) {
      map.delete(prevKey);
    }
    const base = existingReal || pendingEntry || makeEntry(realName, true, null);
    const reachable = Boolean(pendingEntry?.reachable || existingReal?.reachable);
    const status =
      pendingEntry?.status === 'answering' || existingReal?.status === 'answering'
        ? 'answering'
        : pendingEntry?.status || existingReal?.status || 'asking';
    map.set(realName, {
      ...base,
      ...(pendingEntry || {}),
      name: realName,
      thisNode: true,
      isLocalComputer: localIsDesktop,
      nodeNamePending: false,
      status,
      reachable,
      asking: !reachable && status === 'asking',
      os: pendingEntry?.os || existingReal?.os || null,
      arch: pendingEntry?.arch || existingReal?.arch || null,
      version: pendingEntry?.version || existingReal?.version || null,
      build: pendingEntry?.build || existingReal?.build || null,
      system: pendingEntry?.system || existingReal?.system || null,
      sys: pendingEntry?.sys || existingReal?.sys || null,
      jobs: pendingEntry?.jobs || existingReal?.jobs || null,
      runningJobs: Math.max(pendingEntry?.runningJobs || 0, existingReal?.runningJobs || 0),
      canWake: Boolean(pendingEntry?.canWake || existingReal?.canWake),
      lastSeenAt: Math.max(pendingEntry?.lastSeenAt || 0, existingReal?.lastSeenAt || 0) || null,
      lastCheckedAt:
        Math.max(pendingEntry?.lastCheckedAt || 0, existingReal?.lastCheckedAt || 0) || null,
    });
    here = realName;
    localPending = false;
    if (typeof link?.setLocalMachineName === 'function') {
      link.setLocalMachineName(realName);
    }
    if (typeof onLocalNodeResolved === 'function') {
      onLocalNodeResolved(realName);
    }
    emit();
    return true;
  }

  function updateMachine(name, updater) {
    const key = name;
    const isSelected = key === here;
    const prev =
      map.get(key) ||
      makeEntry(key, isSelected, null, {
        isLocalComputer: isSelected && localIsDesktop,
        nodeNamePending: isSelected && localPending,
      });
    const next = updater(prev);
    map.set(key, next);
    emit();
    return next;
  }

  function switchOff(name, error) {
    map.set(name, {
      ...map.get(name),
      status: 'offline',
      reachable: false,
      asking: false,
      unanswered: false,
      fromCache: false,
      lastCheckedAt: now(),
      error,
      reason: firstSentence(error?.message) || 'Did not answer',
      sys: null,
      jobs: null,
      runningJobs: 0,
      busy: false,
      busyState: null,
      busyReasons: [],
    });
  }

  async function ask(tool, args, { on, isHere = false, timeoutMs = detailTimeoutMs } = {}) {
    const answered = () => {
      answers += 1;
      if (isHere || !asksDirectly) hereAnswered = true;
    };
    try {
      const res = await callWithTimeout(link, tool, args, { on, signal }, timeoutMs);
      answered();
      return res;
    } catch (err) {
      if (!isSilence(err)) answered();
      throw err;
    }
  }

  // `here` refuses this device: the others can be asked all the same.
  let refusal = null;
  const noteRefusal = (err) => {
    if (refusal || !isPairingError(err) || signal?.aborted) return;
    refusal = err;
    if (here) switchOff(here, err);
    emit();
  };

  async function fetchMachineDetails(name, isLocal) {
    const on = name || undefined;
    const targetKey = () => (isLocal ? here : name);
    const onErr = isLocal ? noteRefusal : () => {};
    const from = { on, isHere: isLocal };
    const tasks = [
      ask('sys.info', {}, from)
        .then((sys) => {
          if (signal?.aborted || !sys) return;
          if (isLocal && localPending && isRealMachineName(sys.node)) {
            settleLocalName(sys.node);
          }
          updateMachine(targetKey(), (prev) => ({
            ...prev,
            status: 'answering',
            reachable: true,
            asking: false,
            unanswered: false,
            fromCache: false,
            error: null,
            reason: null,
            lastSeenAt: now(),
            os: sys.os?.family || prev.os,
            arch: sys.os?.arch || prev.arch,
            sys,
          }));
        })
        .catch(onErr),
      ask('job.list', { state: 'running', limit: 50 }, from)
        .then((res) => {
          if (signal?.aborted || !res) return;
          const jobs = Array.isArray(res.jobs) ? res.jobs : [];
          updateMachine(targetKey(), (prev) => ({
            ...prev,
            jobs,
            runningJobs: jobs.length,
            busy: jobs.length > 0 || prev.busyState === 'busy' || (prev.busyReasons?.length || 0) > 0,
          }));
        })
        .catch(onErr),
      ask('power.status', {}, from)
        .then((power) => {
          if (signal?.aborted || !power) return;
          const busyState = typeof power?.busy?.state === 'string' ? power.busy.state : null;
          const busyReasons =
            busyState === 'busy' && Array.isArray(power.busy.reasons) ? power.busy.reasons : [];
          updateMachine(targetKey(), (prev) => ({
            ...prev,
            system: power.system || prev.system,
            // The power menu and Jump to offer the other systems and show what is about to happen.
            power: {
              targets: Array.isArray(power.targets) ? power.targets : [],
              pending: power.pending || null,
              sudo: Boolean(power.sudo),
              at: now(),
            },
            busyState,
            busyReasons,
            busy: (prev.runningJobs || 0) > 0 || busyState === 'busy',
          }));
        })
        .catch(onErr),
    ];

    if (isLocal) {
      tasks.push(
        ask('meta.version', {}, from)
          .then((ver) => {
            if (signal?.aborted || !ver) return;
            if (localPending && isRealMachineName(ver.node)) {
              settleLocalName(ver.node);
            }
            updateMachine(targetKey(), (prev) => ({
              ...prev,
              status: 'answering',
              reachable: true,
              asking: false,
              unanswered: false,
              fromCache: false,
              lastSeenAt: now(),
              os: prev.os || ver.os || null,
              arch: prev.arch || ver.arch || null,
              version: ver.version || prev.version,
              build: ver.build || prev.build || null,
            }));
          })
          .catch(onErr),
      );
      if (localPending) {
        tasks.push(
          ask('meta.whoami', {}, from)
            .then((whoami) => {
              if (signal?.aborted || !whoami) return;
              if (isRealMachineName(whoami.node)) {
                settleLocalName(whoami.node);
              }
            })
            .catch(onErr),
        );
      }
    }

    await Promise.all(tasks);
  }

  // Kick off local node details and fleet.list concurrently without waiting for any remote machine.
  const localPromise = fetchMachineDetails(here, true);
  // Silent for the others: it does not say how they are, and would not ask them either.
  let listSilent = false;
  const listAnswer = await ask('fleet.list', {}).catch((err) => {
    listSilent = isSilence(err) || isPairingError(err);
    noteRefusal(err);
    return null;
  });
  if (signal?.aborted) return null;
  const answersByThen = answers;
  // A list that did not come does not say that the machines are gone.
  const fleetList = listAnswer || {
    node: here,
    machines: Array.from(map.values(), (m) => ({ name: m.name, this_node: m.name === here, mac: m.canWake, via: m.byHand })),
  };

  // If the link learned the local node's real name during fleet.list (or a local-pipe fleet.list
  // returned it directly), settle "This computer" into that real name before reconciling rows.
  if (localPending) {
    const linkKnown =
      typeof link?.getLocalMachineName === 'function' ? link.getLocalMachineName() : null;
    if (isRealMachineName(linkKnown)) {
      settleLocalName(linkKnown);
    } else {
      const rawAns = fleetList?.answered_by;
      const answeredViaLocal = !rawAns || isLocalConnectionName(rawAns);
      if (answeredViaLocal) {
        if (isRealMachineName(fleetList?.node)) {
          settleLocalName(fleetList.node);
        } else {
          const selfEntry = (fleetList?.machines || []).find(
            (m) => m?.this_node && isRealMachineName(m.name),
          );
          if (selfEntry) settleLocalName(selfEntry.name);
        }
      }
    }
  }

  const rawAnsweredBy = fleetList?.answered_by;
  const rawListNode = fleetList?.node;
  const answeringNode = isLocalConnectionName(rawAnsweredBy)
    ? here
    : rawAnsweredBy || (isLocalConnectionName(rawListNode) ? here : rawListNode) || here;
  const answeredByPeer = Boolean(
    answeringNode && here && answeringNode !== here && !isLocalConnectionName(answeringNode),
  );
  if (listAnswer && !answeredByPeer) hereAnswered = true;
  const listedMap = new Map();
  for (const m of fleetList?.machines || []) {
    if (m && m.name && !isLocalConnectionName(m.name)) {
      listedMap.set(m.name, m);
    }
  }
  if (here && !listedMap.has(here)) {
    listedMap.set(here, { name: here, this_node: true, systems: [], wake_via: [] });
  }
  if (answeringNode && !isLocalConnectionName(answeringNode) && !listedMap.has(answeringNode)) {
    listedMap.set(answeringNode, { name: answeringNode, this_node: false, systems: [], wake_via: [] });
  }

  // Reconcile the machine map with fleet.toml; never-seen remotes show as `asking`, while machines
  // known to be off stay calmly `offline`. Keep the selected node (`here`) fixed — another node
  // answering `fleet.list` never switches the selected node.
  for (const existing of Array.from(map.keys())) {
    if (!listedMap.has(existing)) map.delete(existing);
  }
  const remoteNames = [];
  for (const [name, listed] of listedMap.entries()) {
    const isSelected = name === here;
    const isAnsweringPeer = answeredByPeer && name === answeringNode;
    const prev = map.get(name);
    if (isSelected) {
      map.set(name, {
        ...(prev ||
          makeEntry(name, true, null, {
            isLocalComputer: localIsDesktop,
            nodeNamePending: localPending,
          })),
        thisNode: true,
        isLocalComputer: localIsDesktop,
        nodeNamePending: localPending,
      });
      if (answeredByPeer && !localPending && !refusal) {
        // Selected node did not answer `fleet.list`; probe it like any peer so if it is off it
        // settles cleanly into `offline` rather than staying `asking`.
        remoteNames.push(name);
      }
    } else if (isAnsweringPeer) {
      map.set(name, {
        ...makeEntry(name, false, prev),
        thisNode: false,
        isLocalComputer: false,
        nodeNamePending: false,
      });
    } else {
      const nextEntry = makeEntry(name, false, prev);
      nextEntry.thisNode = false;
      nextEntry.isLocalComputer = false;
      nextEntry.nodeNamePending = false;
      map.set(name, nextEntry);
      remoteNames.push(name);
    }
    const isSpecial = listed.via || listed.systems?.length > 1 || listed.systems?.[0]?.via === 'command';
    Object.assign(map.get(name), {
      canWake: Boolean(listed.mac || listed.wake_via?.length > 0),
      // Whose fleet.toml says more about it than an address, so that no form here can change it.
      byHand: isSpecial ? answeringNode : '',
    });
  }
  emit();

  // When a peer answered `fleet.list`, fetch live details for that answering peer directly too.
  const answeringPeerPromise = answeredByPeer
    ? fetchMachineDetails(answeringNode, false)
    : Promise.resolve();

  // Probe each remote machine once; machines known to be off are checked quietly at most every
  // `offlineRecheckMs` (always when `forceOffline` is set, or when they are `waking` or were heard lately) without
  // flipping back to `asking`.
  const unsure = [];
  const remotesPromise = runPool(remoteNames, maxConcurrentPings, async (name) => {
    if (signal?.aborted) return;
    const current = map.get(name);
    if (current?.status === 'offline' && !forceOffline && !waking?.has(name)) {
      if (!checkOffline) return;
      const isLate = now() - (current.lastSeenAt || 0) > LATELY_MS;
      if (isLate && current.lastCheckedAt && now() - current.lastCheckedAt < offlineRecheckMs) return;
    }

    let pingEntry = null;
    let pingErr = null;
    // Where the list got no answer, this question to the same machine would get none either.
    let silent = asksDirectly && listSilent;
    const ping = async () => {
      const res = await ask(
        'fleet.ping',
        { machines: [name], timeout_s: pingTimeoutS },
        { timeoutMs: pingClientTimeoutMs },
      );
      const list = Array.isArray(res?.results) ? res.results : [];
      return list.find((r) => r.machine === name) || list[0] || null;
    };
    if (!silent) {
      try {
        pingEntry = await ping();
      } catch (err) {
        pingErr = err;
        silent = isSilence(err) || isPairingError(err);
      }
    }
    if (signal?.aborted) return;
    if (silent) {
      const before = listSilent ? answersByThen : answers;
      try {
        // One answer can get lost. Where nothing is heard at all, asking twice only takes longer.
        if (!asksDirectly && (answers === 0 || refusal)) throw pingErr;
        pingEntry = asksDirectly ? { ...(await ask('meta.version', {}, { on: name })), reachable: true } : await ping();
      } catch (err) {
        if (isSilence(err) || (isPairingError(err) && !asksDirectly)) {
          unsure.push({ name, before, error: err });
          return;
        }
        pingErr = err;
      }
      if (signal?.aborted) return;
    }

    if (!pingEntry || !pingEntry.reachable) {
      const error = pingEntry?.error || pingErr || {
        code: 'unreachable',
        message: 'Did not answer.',
        hint: null,
        machine: name,
      };
      switchOff(name, error);
      emit();
      return;
    }
    if (name === here) hereAnswered = true;

    const checkedAt = now();
    updateMachine(name, (prev) => ({
      ...prev,
      status: 'answering',
      reachable: true,
      asking: false,
      unanswered: false,
      fromCache: false,
      error: null,
      reason: null,
      lastSeenAt: checkedAt,
      lastCheckedAt: checkedAt,
      os: pingEntry.os || prev.os,
      arch: pingEntry.arch || prev.arch,
      version: pingEntry.version || prev.version,
      build: pingEntry.build || prev.build || null,
      system: pingEntry.system || prev.system,
      latencyMs: pingEntry.latency_ms ?? null,
    }));

    await fetchMachineDetails(name, false);
  });

  await Promise.all([localPromise, answeringPeerPromise, remotesPromise]);
  if (signal?.aborted) return null;

  const markSilent = (isSilent) => {
    for (const [name, m] of map) if (isSilent(m)) map.set(name, { ...m, unanswered: true });
  };
  if (answers === 0) {
    markSilent((m) => m.asking || m.reachable);
    paint();
    throw {
      code: 'unreachable',
      message: 'No machine can be reached right now.',
      hint: null,
      machine: null,
      details: { reason: 'cut_off' },
    };
  }
  // Silence says that a machine is off only where it was asked itself and another one is heard.
  const lost = new Set();
  for (const { name, before, error } of unsure) {
    if (asksDirectly && answers > before) switchOff(name, error);
    else lost.add(name);
  }
  const hereEntry = here ? map.get(here) : null;
  // This computer itself is never off.
  const hereIsOff = hereEntry?.reachable
    ? !hereAnswered && !hereEntry.isLocalComputer
    : hereEntry?.status === 'asking' || hereEntry?.asking;
  if (refusal || hereIsOff) switchOff(here, refusal);
  markSilent((m) => m.asking || (m.reachable && lost.has(m.name)));

  activeCachedAt = null;
  if (paintTimer !== null) clearTimeout(paintTimer);
  const finalSnap = { ...snapshot(true), error: refusal };
  if (typeof onUpdate === 'function') onUpdate(finalSnap);
  if (typeof onSettled === 'function') onSettled(finalSnap);
  return finalSnap;
}
