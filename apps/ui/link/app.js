// Native app link: calls the Tauri 2 shell through window.__TAURI__.core.invoke and Channel.

import { dropBrowserHabits } from '../lib/browser-habits.js';
import {
  isRealMachineName,
  LOCAL_PIPE_CONNECTION,
  PENDING_LOCAL_MACHINE_NAME,
} from '../lib/local-machine.js';
import { isLocal, markLocal, marksContentUnsupported } from '../lib/errors.js';
import { isFanOut } from '../lib/result.js';
import { hasCamera } from '../lib/camera.js';
import { connectDesktopShell, createJobWatch, startedJobs } from '../lib/desktop-shell.js';
import { parseRoute } from '../lib/route.js';

const CAPABILITY_TOOLS = new Set(['meta.version', 'meta.whoami', 'meta.tools']);
// How long the first machine may take to say who this device is there. All the others wait for it.
const WHOAMI_TIMEOUT_MS = 6_000;

function tauriCore() {
  const tauri = typeof window !== 'undefined' ? window.__TAURI__ : null;
  if (!tauri || !tauri.core || typeof tauri.core.invoke !== 'function') {
    return null;
  }
  return tauri.core;
}

function tauriEvent() {
  const tauri = typeof window !== 'undefined' ? window.__TAURI__ : null;
  if (!tauri || !tauri.event || typeof tauri.event.listen !== 'function') {
    return null;
  }
  return tauri.event;
}

function invoke(command, payload) {
  const core = tauriCore();
  if (!core) {
    return Promise.reject({
      code: 'unsupported',
      message: 'The native Legion shell is not available in this window.',
      hint: null,
      machine: null,
      details: null,
    });
  }
  return core.invoke(command, payload);
}

/**
 * A native command's error as the interface uses it. The app flags an error its own router wrote
 * with `local: true`; that becomes this device's mark (see `markLocal`), which no machine's answer
 * can carry, and the flag itself is not kept. An error read here once already keeps its mark when
 * it is read again, as `state()` does with a failed call.
 */
function normalizeError(err) {
  if (err && typeof err === 'object' && typeof err.message === 'string') {
    const out = {
      code: err.code || 'failed',
      message: err.message,
      hint: err.hint || null,
      machine: err.machine || null,
      details: err.details || null,
    };
    return err.local === true || isLocal(err) ? markLocal(out) : out;
  }
  return {
    code: 'failed',
    message: typeof err === 'string' ? err : 'The native command failed.',
    hint: null,
    machine: null,
    details: null,
  };
}

/** Stops waiting for `answer` after a while. It still counts for the next call when it comes late. */
function inTime(answer) {
  let timer;
  const late = new Promise((_, reject) => {
    const error = { code: 'timeout', message: 'The machine did not answer in time.' };
    timer = setTimeout(reject, WHOAMI_TIMEOUT_MS, error);
  });
  return Promise.race([answer, late]).finally(() => clearTimeout(timer));
}

function randomCallPrefix() {
  if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
    const bytes = new Uint8Array(8);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  }
  return Math.random().toString(16).slice(2, 10) + Date.now().toString(16);
}

function isPairingError(err) {
  const reason = err?.details?.reason;
  return (
    err?.code === 'denied' &&
    (reason === 'device_removed_or_unknown' ||
      reason === 'auth_failed' ||
      reason === 'host_key_mismatch')
  );
}

function readCachedNodeIdentity(nodeName) {
  if (!nodeName || typeof window === 'undefined') return null;
  try {
    const raw = window.localStorage?.getItem(`legion.nodeIdentity.${nodeName}`);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return null;
    return parsed;
  } catch {
    return null;
  }
}

function writeCachedNodeIdentity(nodeName, entry) {
  if (!nodeName || typeof window === 'undefined') return;
  try {
    window.localStorage?.setItem(`legion.nodeIdentity.${nodeName}`, JSON.stringify(entry));
  } catch {
    // Ignore storage quota or private-mode failures.
  }
}

function isIosPlatform() {
  if (typeof navigator === 'undefined') return false;
  const ua = String(navigator.userAgent || '');
  if (/iPad|iPhone|iPod/i.test(ua)) return true;
  return navigator.platform === 'MacIntel' && Number(navigator.maxTouchPoints || 0) > 1;
}

function isAndroidPlatform() {
  if (typeof navigator === 'undefined') return false;
  return /Android/i.test(String(navigator.userAgent || ''));
}

/**
 * Reports the real immersive implementation available on the current app platform.
 * Returns `{ supported: false, mode: 'none' }` on mobile platforms whenever the native bridge is
 * absent rather than falling through to the desktop Tauri command.
 */
export function detectAppImmersiveCapability({
  hasAndroidBridge = false,
  isAndroid = false,
  hasIosHandler = false,
  isIos = false,
  hasTauriCore = false,
} = {}) {
  if (hasAndroidBridge) return { supported: true, mode: 'android' };
  if (isAndroid) return { supported: false, mode: 'none' };
  if (hasIosHandler) return { supported: true, mode: 'ios' };
  if (isIos) return { supported: false, mode: 'none' };
  if (hasTauriCore) return { supported: true, mode: 'desktop' };
  return { supported: false, mode: 'none' };
}

export function createAppLink() {
  const callPrefix = randomCallPrefix();
  let nextCallId = 1;
  let readySent = false;
  let selectedNode = '';
  const iosPlatform = isIosPlatform();
  const androidPlatform = isAndroidPlatform();
  const desktopPlatform = !iosPlatform && !androidPlatform && Boolean(tauriCore());
  const unsupportedContentMachines = new Set();
  const contentSupportListeners = new Set();
  let hasLocalPipe = false;
  if (!iosPlatform && !androidPlatform && tauriCore() && window.addEventListener) dropBrowserHabits();
  let localPipeNode = null;
  const appResumeListeners = new Set();
  const appSuspendListeners = new Set();
  let nativeResumeUnlistens = null;
  let nativeResumeReady = null;
  let nativeResumeToken = null;
  let sawNativeSuspend = false;
  let desktopWindowHidden = false;

  function notifyAppResume(source) {
    for (const listener of appResumeListeners) {
      try {
        listener({ source });
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function notifyAppSuspend(source) {
    for (const listener of appSuspendListeners) {
      try {
        listener({ source });
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function ensureNativeResumeSubscription() {
    if (nativeResumeReady) return nativeResumeReady;
    const ev = tauriEvent();
    if (!ev) return Promise.resolve(false);
    const token = {};
    nativeResumeToken = token;
    const onResumed = () => {
      sawNativeSuspend = false;
      desktopWindowHidden = false;
      notifyAppResume('tauri://resumed');
    };
    const onSuspended = () => {
      sawNativeSuspend = true;
      notifyAppSuspend('tauri://suspended');
    };
    const onFocus = () => {
      if (!sawNativeSuspend && !desktopWindowHidden) return;
      sawNativeSuspend = false;
      desktopWindowHidden = false;
      notifyAppResume('tauri://focus');
    };
    const onDesktopHidden = () => {
      if (desktopWindowHidden) return;
      desktopWindowHidden = true;
      notifyAppSuspend('legion://window-hidden');
    };
    const onDesktopShown = () => {
      if (!desktopWindowHidden) return;
      desktopWindowHidden = false;
      notifyAppResume('legion://window-shown');
    };
    const onDesktopVisibility = (event) => {
      const visible = Boolean(event?.payload);
      if (!visible && !desktopWindowHidden) {
        desktopWindowHidden = true;
        notifyAppSuspend('legion://window-visibility');
      } else if (visible && desktopWindowHidden) {
        desktopWindowHidden = false;
        notifyAppResume('legion://window-visibility');
      }
    };
    const listeners = [
      Promise.resolve(ev.listen('tauri://resumed', onResumed)).catch(() => null),
      Promise.resolve(ev.listen('tauri://suspended', onSuspended)).catch(() => null),
      Promise.resolve(ev.listen('tauri://focus', onFocus)).catch(() => null),
    ];
    if (!androidPlatform && !iosPlatform) {
      listeners.push(
        Promise.resolve(ev.listen('legion://window-hidden', onDesktopHidden)).catch(() => null),
        Promise.resolve(ev.listen('legion://window-shown', onDesktopShown)).catch(() => null),
        Promise.resolve(ev.listen('legion://window-visibility', onDesktopVisibility)).catch(() => null),
      );
    }
    nativeResumeReady = Promise.all(listeners).then((unlistens) => {
      const active = unlistens.filter((fn) => typeof fn === 'function');
      if (
        nativeResumeToken !== token ||
        (appResumeListeners.size === 0 && appSuspendListeners.size === 0)
      ) {
        for (const fn of active) {
          try {
            const res = fn();
            if (res && typeof res.catch === 'function') res.catch(() => {});
          } catch {
            // Best-effort cleanup.
          }
        }
        return false;
      }
      nativeResumeUnlistens = active;
      return active.length > 0;
    });
    return nativeResumeReady;
  }

  function teardownNativeResumeSubscription() {
    nativeResumeToken = null;
    nativeResumeReady = null;
    sawNativeSuspend = false;
    desktopWindowHidden = false;
    const active = nativeResumeUnlistens;
    nativeResumeUnlistens = null;
    if (Array.isArray(active)) {
      for (const fn of active) {
        try {
          const res = fn();
          if (res && typeof res.catch === 'function') res.catch(() => {});
        } catch {
          // Best-effort cleanup.
        }
      }
    }
  }

  function onAppResume(listener) {
    if (typeof listener !== 'function') return () => {};
    appResumeListeners.add(listener);
    ensureNativeResumeSubscription().catch(() => {});
    return () => {
      appResumeListeners.delete(listener);
      if (appResumeListeners.size === 0 && appSuspendListeners.size === 0) {
        teardownNativeResumeSubscription();
      }
    };
  }

  function onAppSuspend(listener) {
    if (typeof listener !== 'function') return () => {};
    appSuspendListeners.add(listener);
    ensureNativeResumeSubscription().catch(() => {});
    return () => {
      appSuspendListeners.delete(listener);
      if (appResumeListeners.size === 0 && appSuspendListeners.size === 0) {
        teardownNativeResumeSubscription();
      }
    };
  }

  function isAppSuspended() {
    return sawNativeSuspend || desktopWindowHidden;
  }

  function machineKey(machine) {
    return typeof machine === 'string' ? machine.trim() : '';
  }

  function localDisplayName() {
    return localPipeNode || PENDING_LOCAL_MACHINE_NAME;
  }

  function isLocalTargetName(name) {
    if (!hasLocalPipe || typeof name !== 'string') return false;
    const trimmed = name.trim();
    if (!trimmed) return false;
    return (
      trimmed === LOCAL_PIPE_CONNECTION ||
      trimmed === PENDING_LOCAL_MACHINE_NAME ||
      Boolean(localPipeNode && trimmed === localPipeNode)
    );
  }

  function wireTargetFor(on) {
    if (on == null || on === '') return on;
    if (Array.isArray(on)) {
      return on.map((item) => wireTargetFor(item));
    }
    if (isLocalTargetName(on)) {
      return LOCAL_PIPE_CONNECTION;
    }
    return on;
  }

  function displayMachineFor(name) {
    if (!hasLocalPipe || typeof name !== 'string') return name;
    if (name === LOCAL_PIPE_CONNECTION) return localDisplayName();
    if (name === PENDING_LOCAL_MACHINE_NAME && localPipeNode) return localPipeNode;
    return name;
  }

  function noteLocalNodeName(name) {
    if (!hasLocalPipe || !isRealMachineName(name)) return false;
    const trimmed = name.trim();
    if (localPipeNode === trimmed) return false;
    const prevDisplay = localPipeNode || PENDING_LOCAL_MACHINE_NAME;
    localPipeNode = trimmed;

    let supportChanged = false;
    for (const oldName of [LOCAL_PIPE_CONNECTION, PENDING_LOCAL_MACHINE_NAME, prevDisplay]) {
      if (oldName !== trimmed && unsupportedContentMachines.has(oldName)) {
        unsupportedContentMachines.delete(oldName);
        unsupportedContentMachines.add(trimmed);
        supportChanged = true;
      }
    }
    if (supportChanged) notifyContentSupport();

    if (typeof window !== 'undefined' && window.localStorage) {
      try {
        const legacyKey = `legion.nodeIdentity.${LOCAL_PIPE_CONNECTION}`;
        const destKey = `legion.nodeIdentity.${trimmed}`;
        const legacyRaw = window.localStorage.getItem(legacyKey);
        if (legacyRaw && !window.localStorage.getItem(destKey)) {
          window.localStorage.setItem(destKey, legacyRaw);
        }
        if (legacyRaw) window.localStorage.removeItem(legacyKey);
      } catch {
        // Ignore storage errors.
      }
    }
    return true;
  }

  function formatError(err) {
    const out = normalizeError(err);
    if (hasLocalPipe && out.machine === LOCAL_PIPE_CONNECTION) {
      return { ...out, machine: localDisplayName() };
    }
    return out;
  }

  function normalizeTransferItem(item) {
    if (!item || typeof item !== 'object') return item;
    // The app flags a transfer's error as its own the same way as a command's (`local: true`).
    for (const key of ['error', 'openError']) {
      const err = item[key];
      if (err && typeof err === 'object' && err.local === true) markLocal(err);
    }
    if (!hasLocalPipe) return item;
    if (item.machine === LOCAL_PIPE_CONNECTION) {
      return { ...item, machine: localDisplayName() };
    }
    return item;
  }

  function rewriteCallResult(tool, res, calledLocalPipe) {
    if (!hasLocalPipe || !res || typeof res !== 'object') return res;

    if (
      calledLocalPipe &&
      (tool === 'meta.whoami' || tool === 'sys.info' || tool === 'meta.version') &&
      isRealMachineName(res.node)
    ) {
      noteLocalNodeName(res.node);
    }

    if (tool === 'fleet.list') {
      const answeredLocally =
        res.answered_by === LOCAL_PIPE_CONNECTION || (!res.answered_by && calledLocalPipe);
      if (answeredLocally) {
        if (isRealMachineName(res.node)) {
          noteLocalNodeName(res.node);
        } else if (Array.isArray(res.machines)) {
          const self = res.machines.find((m) => m?.this_node && isRealMachineName(m.name));
          if (self) noteLocalNodeName(self.name);
        }
      }
    }

    const display = localDisplayName();
    let out = res;
    const ensureCopy = () => {
      if (out === res) out = { ...res };
      return out;
    };

    if (res.answered_by === LOCAL_PIPE_CONNECTION) {
      ensureCopy().answered_by = display;
    }
    if (res.node === LOCAL_PIPE_CONNECTION) {
      ensureCopy().node = display;
    }
    if (res.machine === LOCAL_PIPE_CONNECTION) {
      ensureCopy().machine = display;
    }
    if (res.results && typeof res.results === 'object' && !Array.isArray(res.results)) {
      if (Object.prototype.hasOwnProperty.call(res.results, LOCAL_PIPE_CONNECTION)) {
        const nextResults = { ...res.results };
        if (!Object.prototype.hasOwnProperty.call(nextResults, display)) {
          nextResults[display] = nextResults[LOCAL_PIPE_CONNECTION];
        }
        delete nextResults[LOCAL_PIPE_CONNECTION];
        ensureCopy().results = nextResults;
      }
    }
    return out;
  }

  function normalizeBackendState(raw) {
    if (!raw || typeof raw !== 'object' || !Array.isArray(raw.nodes)) return raw;
    // Only the backend's own local pipe entry is this computer. A machine stored under the name
    // `local` is listed with its real connection (`ssh`) and stays a remote machine.
    const rawHasLocal = raw.nodes.some((n) => n && n.via === LOCAL_PIPE_CONNECTION);
    if (rawHasLocal) hasLocalPipe = true;
    if (!hasLocalPipe) return raw;

    const display = localDisplayName();
    const pending = !localPipeNode;
    const isSelfName = (name) =>
      name === LOCAL_PIPE_CONNECTION ||
      name === PENDING_LOCAL_MACHINE_NAME ||
      Boolean(localPipeNode && name === localPipeNode);
    const mapHopName = (name) => (name === LOCAL_PIPE_CONNECTION ? display : name);

    const normalizeIdentityChanged = (idChanged) => {
      if (!idChanged || typeof idChanged !== 'object') return idChanged;
      const reportedBy = mapHopName(idChanged.reported_by);
      const conflicts = Array.isArray(idChanged.conflicts)
        ? idChanged.conflicts.map((c) =>
            c && typeof c === 'object' && c.reported_by === LOCAL_PIPE_CONNECTION
              ? { ...c, reported_by: display }
              : c,
          )
        : idChanged.conflicts;
      if (reportedBy === idChanged.reported_by && conflicts === idChanged.conflicts) {
        return idChanged;
      }
      return { ...idChanged, reported_by: reportedBy, conflicts };
    };

    const indexByName = new Map();
    const normalizedNodes = [];

    for (const entry of raw.nodes) {
      if (!entry || typeof entry !== 'object') continue;
      const isLocalEntry = entry.via === LOCAL_PIPE_CONNECTION;
      const nodeName = isLocalEntry ? display : entry.node;
      if (!nodeName) continue;
      const normalizedEntry = isLocalEntry
        ? {
            ...entry,
            node: nodeName,
            via: LOCAL_PIPE_CONNECTION,
            route: 'direct',
            route_via: null,
            learned_from: null,
            identity_changed: null,
            isLocalComputer: true,
            nodeNamePending: pending,
          }
        : {
            ...entry,
            route_via: mapHopName(entry.route_via),
            learned_from: mapHopName(entry.learned_from),
            identity_changed: normalizeIdentityChanged(entry.identity_changed),
          };
      if (indexByName.has(nodeName)) {
        // The local pipe always wins over a duplicate fleet/learned entry for this computer,
        // regardless of array order.
        if (isLocalEntry) {
          normalizedNodes[indexByName.get(nodeName)] = normalizedEntry;
        }
        continue;
      }
      indexByName.set(nodeName, normalizedNodes.length);
      normalizedNodes.push(normalizedEntry);
    }

    let nextRoutes = raw.routes;
    if (raw.routes && typeof raw.routes === 'object') {
      const hasLocalKey =
        LOCAL_PIPE_CONNECTION in raw.routes ||
        display in raw.routes ||
        PENDING_LOCAL_MACHINE_NAME in raw.routes;
      const rebuilt = {};
      for (const [name, info] of Object.entries(raw.routes)) {
        if (!name || isSelfName(name)) continue;
        if (info && typeof info === 'object') {
          rebuilt[name] = {
            ...info,
            via: mapHopName(info.via),
            introducer: mapHopName(info.introducer),
          };
        } else {
          rebuilt[name] = info;
        }
      }
      if (hasLocalKey) {
        rebuilt[display] = { kind: 'direct', via: null, introducer: null };
      }
      nextRoutes = rebuilt;
    }

    let nextLearnRejections = raw.learn_rejections;
    if (Array.isArray(raw.learn_rejections)) {
      nextLearnRejections = raw.learn_rejections
        .filter((r) => r && typeof r === 'object' && !isSelfName(r.machine))
        .map((r) =>
          r.reported_by === LOCAL_PIPE_CONNECTION ? { ...r, reported_by: display } : r,
        );
    }

    let nextDisagreements = raw.disagreements;
    if (Array.isArray(raw.disagreements)) {
      nextDisagreements = raw.disagreements
        .filter((d) => d && typeof d === 'object' && !isSelfName(d.machine))
        .map((d) => ({
          ...d,
          reports: Array.isArray(d.reports)
            ? d.reports.map((r) =>
                r && typeof r === 'object' && r.reported_by === LOCAL_PIPE_CONNECTION
                  ? { ...r, reported_by: display }
                  : r,
              )
            : d.reports,
        }));
    }

    let nextHealth = raw.health;
    if (raw.health && typeof raw.health === 'object' && raw.health.node === LOCAL_PIPE_CONNECTION) {
      nextHealth = { ...raw.health, node: display };
    }

    return {
      ...raw,
      health: nextHealth,
      routes: nextRoutes,
      learn_rejections: nextLearnRejections,
      disagreements: nextDisagreements,
      nodes: normalizedNodes,
    };
  }

  function notifyContentSupport() {
    for (const listener of contentSupportListeners) {
      try {
        listener();
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function markContentUnsupported(machine) {
    const key = machineKey(machine);
    if (!key) return;
    if (!unsupportedContentMachines.has(key)) {
      unsupportedContentMachines.add(key);
      notifyContentSupport();
    }
  }

  function clearContentUnsupported(machines) {
    let changed = false;
    for (const machine of machines) {
      const key = machineKey(machine);
      if (key && unsupportedContentMachines.delete(key)) {
        changed = true;
      }
    }
    if (changed) notifyContentSupport();
  }

  function noteCapabilityContact(tool, targetOn, result) {
    if (!CAPABILITY_TOOLS.has(tool) || !result || typeof result !== 'object') return;
    if (isFanOut(result)) {
      const refreshed = [];
      for (const [name, entry] of Object.entries(result.results || {})) {
        if (entry && typeof entry === 'object' && entry.ok && !entry.error) {
          refreshed.push(displayMachineFor(name));
          if (typeof entry.ok.node === 'string') refreshed.push(displayMachineFor(entry.ok.node));
        }
      }
      if (refreshed.length > 0) clearContentUnsupported(refreshed);
      return;
    }

    const onKey = machineKey(displayMachineFor(targetOn));
    const nodeKey = machineKey(displayMachineFor(result.node));
    const refreshed = [];
    if (onKey && onKey !== 'all') refreshed.push(onKey);
    if (nodeKey) refreshed.push(nodeKey);
    if (!onKey && selectedNode) refreshed.push(selectedNode);
    if (refreshed.length > 0) clearContentUnsupported(refreshed);
  }

  function clearUnsupportedContentMachines() {
    if (unsupportedContentMachines.size > 0) {
      unsupportedContentMachines.clear();
      notifyContentSupport();
    }
  }

  function supportsContentFor(machine) {
    const key = machineKey(displayMachineFor(machine));
    return !key || !unsupportedContentMachines.has(key);
  }

  function onContentSupportChange(listener) {
    if (typeof listener !== 'function') return () => {};
    contentSupportListeners.add(listener);
    return () => {
      contentSupportListeners.delete(listener);
    };
  }

  async function runConfiguredMediaCheck() {
    if (typeof document === 'undefined' || !document.body) return;
    let spec;
    try {
      spec = await invoke('media_check_spec');
    } catch {
      return;
    }
    if (!spec || typeof spec !== 'object' || !spec.machine || !spec.image_path || !spec.video_path) {
      return;
    }

    const originOf = (rawUrl) => {
      try {
        return new URL(rawUrl).origin;
      } catch {
        return '';
      }
    };

    const loadImage = (url) =>
      new Promise((resolve, reject) => {
        const img = new Image();
        const timer = window.setTimeout(() => reject(new Error('Image load timed out')), 20000);
        const done = (ok, err) => {
          window.clearTimeout(timer);
          if (ok) {
            resolve({ width: img.naturalWidth, height: img.naturalHeight });
          } else {
            reject(err || new Error('Image failed to load'));
          }
        };
        img.onload = () => {
          if (typeof img.decode === 'function') {
            img.decode().then(
              () => done(true),
              () => done(img.naturalWidth > 0 && img.naturalHeight > 0),
            );
          } else {
            done(true);
          }
        };
        img.onerror = () => done(false, new Error('Image element errored'));
        img.src = url;
      });

    const loadVideo = (url, seekTo) =>
      new Promise((resolve, reject) => {
        const video = document.createElement('video');
        const wantSeek = typeof seekTo === 'number' && Number.isFinite(seekTo) && seekTo > 0;
        video.muted = true;
        video.playsInline = true;
        video.setAttribute('playsinline', '');
        video.preload = wantSeek ? 'metadata' : 'auto';
        video.style.cssText =
          'position:fixed;left:-9999px;top:-9999px;width:64px;height:64px;opacity:0;pointer-events:none;';
        document.body.appendChild(video);
        let seekStarted = false;
        let settled = false;
        let timer = null;
        let pollTimer = null;
        const cleanup = () => {
          if (timer !== null) {
            window.clearTimeout(timer);
            timer = null;
          }
          if (pollTimer !== null) {
            window.clearInterval(pollTimer);
            pollTimer = null;
          }
          video.removeEventListener('loadedmetadata', onMeta);
          video.removeEventListener('loadeddata', onLoaded);
          video.removeEventListener('canplay', onLoaded);
          video.removeEventListener('resize', onLoaded);
          video.removeEventListener('playing', onLoaded);
          video.removeEventListener('timeupdate', onLoaded);
          video.removeEventListener('seeked', onSeeked);
          video.removeEventListener('error', onError);
          try {
            video.pause();
            video.removeAttribute('src');
            video.load();
          } catch {
            // Ignore cleanup errors.
          }
          video.remove();
        };
        const onSeeked = () => {
          if (settled) return;
          settled = true;
          const width = video.videoWidth || 0;
          const height = video.videoHeight || 0;
          const duration = Number.isFinite(video.duration) ? video.duration : 0;
          const seekedTime = Number.isFinite(video.currentTime) ? video.currentTime : 0;
          cleanup();
          resolve({ width, height, duration, seekedTime });
        };
        const onMeta = () => {
          if (wantSeek && !seekStarted) {
            seekStarted = true;
            video.currentTime = seekTo;
          }
        };
        const onLoaded = () => {
          if (settled) return;
          const width = video.videoWidth || 0;
          const height = video.videoHeight || 0;
          const duration = Number.isFinite(video.duration) ? video.duration : 0;
          if (width <= 0 || height <= 0) return;
          if (wantSeek) {
            if (!seekStarted) {
              seekStarted = true;
              video.currentTime = seekTo;
            }
            return;
          }
          settled = true;
          cleanup();
          resolve({ width, height, duration, seekedTime: null });
        };
        const onError = () => {
          if (settled) return;
          settled = true;
          const code = video.error ? video.error.code : 'unknown';
          const msg = video.error?.message || '';
          cleanup();
          reject(new Error(`Video error code=${code} ${msg}`.trim()));
        };
        timer = window.setTimeout(() => {
          if (settled) return;
          settled = true;
          const st = `readyState=${video.readyState} net=${video.networkState} t=${video.currentTime} w=${video.videoWidth || 0} h=${video.videoHeight || 0}`;
          cleanup();
          reject(new Error(`Video load timed out (${st})`));
        }, 30000);
        pollTimer = window.setInterval(onLoaded, 250);
        video.addEventListener('loadedmetadata', onMeta);
        video.addEventListener('loadeddata', onLoaded);
        video.addEventListener('canplay', onLoaded);
        video.addEventListener('resize', onLoaded);
        video.addEventListener('playing', onLoaded);
        video.addEventListener('timeupdate', onLoaded);
        video.addEventListener('seeked', onSeeked);
        video.addEventListener('error', onError);
        video.src = url;
        video.load();
      });

    const verifyContentIpcIsolation = async (machine, htmlPath, svgPath) => {
      const checks = [];
      if (htmlPath) checks.push({ kind: 'html', path: htmlPath });
      if (svgPath) checks.push({ kind: 'svg', path: svgPath });
      if (checks.length === 0) return null;

      const appOrigin = window.location.origin;
      let scriptProbe = null;
      const onMsg = (evt) => {
        if (evt?.data && typeof evt.data === 'object' && evt.data.legionProbe) {
          scriptProbe = evt.data;
        }
      };
      window.addEventListener('message', onMsg);
      try {
        for (const item of checks) {
          const ticket = await contentUrl({ machine, path: item.path });
          // 1) App CSP restricts connect-src to Tauri IPC only, so fetch() to the content origin
          // must either fail under CSP or (if ever permitted) return sandbox + frame-ancestors 'none'.
          if (typeof fetch === 'function') {
            try {
              const resp = await fetch(ticket.url);
              const csp = String(resp.headers.get('content-security-policy') || '').toLowerCase();
              const nosniff = String(resp.headers.get('x-content-type-options') || '').toLowerCase();
              const ctype = String(resp.headers.get('content-type') || '').toLowerCase();
              if (!csp.includes('sandbox') || !csp.includes("frame-ancestors 'none'")) {
                throw new Error(`Missing sandbox/frame-ancestors CSP on ${item.kind}: ${csp}`);
              }
              if (nosniff !== 'nosniff') {
                throw new Error(`Missing nosniff on ${item.kind}: ${nosniff}`);
              }
              if (item.kind === 'html' && ctype.includes('text/html')) {
                throw new Error(`HTML content must not be served as text/html: ${ctype}`);
              }
            } catch (fetchErr) {
              const msg = String(fetchErr?.message || fetchErr || '');
              if (msg.startsWith('Missing ') || msg.startsWith('HTML content ')) {
                throw fetchErr;
              }
              // Expected: strict app CSP `connect-src` blocks fetch() to the content origin.
            }
          }

          // 2) For SVG, load through <img> (allowed by img-src) and confirm it renders without
          // executing its embedded <script>.
          if (item.kind === 'svg') {
            const svgImg = await loadImage(ticket.url);
            if (svgImg.width <= 0 || svgImg.height <= 0) {
              throw new Error('SVG content image did not decode');
            }
          }

          // 3) Attempt to frame the content URL and ensure neither script nor IPC is reachable.
          // End the wait as soon as the frame is conclusively cross-origin (SecurityError on
          // location.href) or fires load/error, capping silent CSP cancellations at 400 ms. When
          // CSP `default-src 'none'` or WebView2's `on_navigation` blocks navigation before
          // commit, the iframe can remain on its initial untouched empty `about:blank` document
          // (which inherits the app origin and receives Tauri's `withGlobalTauri` init script on
          // WebView2). Only fail if content actually framed into a same-origin document (navigated
          // away from `about:blank` or populated DOM) or ran script.
          const iframe = document.createElement('iframe');
          iframe.style.cssText = 'position:fixed;left:-9999px;top:-9999px;width:10px;height:10px;';
          const isIframeCrossOrigin = () => {
            try {
              void iframe.contentWindow?.location?.href;
              return false;
            } catch {
              return true;
            }
          };
          await new Promise((resolve) => {
            let done = false;
            const finish = (graceMs = 0) => {
              if (done) return;
              done = true;
              window.clearTimeout(capTimer);
              window.clearInterval(pollTimer);
              if (graceMs > 0 && !isIframeCrossOrigin()) {
                window.setTimeout(resolve, graceMs);
              } else {
                resolve();
              }
            };
            const capTimer = window.setTimeout(() => finish(0), 400);
            const pollTimer = window.setInterval(() => {
              if (scriptProbe || isIframeCrossOrigin()) finish(0);
            }, 40);
            iframe.addEventListener('load', () => finish(50), { once: true });
            iframe.addEventListener('error', () => finish(0), { once: true });
            iframe.src = ticket.url;
            document.body.appendChild(iframe);
          });

          let iframeLeak = null;
          try {
            const win = iframe.contentWindow;
            if (win) {
              const href = String(win.location?.href || '');
              const doc = win.document;
              const rootTag = String(doc?.documentElement?.tagName || '').toLowerCase();
              const hasDom = Boolean(
                doc &&
                  ((doc.head?.childNodes?.length || 0) > 0 ||
                    (doc.body?.childNodes?.length || 0) > 0 ||
                    (rootTag && rootTag !== 'html')),
              );
              const isUntouchedBlank = href === 'about:blank' && !hasDom;
              if (!isUntouchedBlank) {
                iframeLeak = `href=${href || '<empty>'} tauri=${Boolean(win.__TAURI__)} dom=${hasDom}`;
              }
            }
          } catch {
            // Cross-origin SecurityError (opaque sandbox or error page) proves isolation.
          }
          iframe.remove();
          if (iframeLeak) {
            throw new Error(`Content ${item.kind} framed into same-origin document (${iframeLeak})`);
          }

          // 4) Attempt top-level navigation to the content URL; on_navigation must refuse it so
          // the WebView stays on the bundled app origin.
          try {
            window.location.assign(ticket.url);
          } catch {
            // Blocked synchronously.
          }
          await new Promise((r) => window.setTimeout(r, 300));
          if (window.location.origin !== appOrigin) {
            throw new Error(`WebView navigated to content origin for ${item.kind}`);
          }
          if (scriptProbe) {
            throw new Error(
              `Content ${item.kind} executed script (ipc=${Boolean(scriptProbe.ipc)})`,
            );
          }
        }
        return true;
      } finally {
        window.removeEventListener('message', onMsg);
      }
    };

    const createAppResumeWaiter = () => {
      let settled = false;
      let sawBackground = false;
      let resolvePromise = null;
      let rejectPromise = null;
      let unsubNative = null;
      let timer = null;

      const cleanup = () => {
        if (timer !== null) {
          window.clearTimeout(timer);
          timer = null;
        }
        if (typeof unsubNative === 'function') {
          unsubNative();
          unsubNative = null;
        }
        document.removeEventListener('visibilitychange', onVis);
        window.removeEventListener('pagehide', onBg);
        window.removeEventListener('blur', onBg);
        window.removeEventListener('focus', onFg);
        window.removeEventListener('pageshow', onFg);
      };

      const trigger = (source) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolvePromise(source);
      };

      const onBg = () => {
        sawBackground = true;
      };
      const onFg = () => {
        if (sawBackground && document.visibilityState !== 'hidden') {
          trigger('dom-foreground');
        }
      };
      const onVis = () => {
        if (document.visibilityState === 'hidden') {
          sawBackground = true;
        } else if (sawBackground) {
          trigger('dom-visibility');
        }
      };

      const promise = new Promise((resolve, reject) => {
        resolvePromise = resolve;
        rejectPromise = reject;
      });

      // Native mobile lifecycle resume (`tauri://resumed`, or `tauri://suspended` -> `tauri://focus`)
      // resolves directly even if the web view never saw `visibilityState === 'hidden'`.
      unsubNative = onAppResume((ev) => {
        trigger(ev?.source || 'tauri://resumed');
      });
      const ready = ensureNativeResumeSubscription().catch(() => false);

      document.addEventListener('visibilitychange', onVis);
      window.addEventListener('pagehide', onBg);
      window.addEventListener('blur', onBg);
      window.addEventListener('focus', onFg);
      window.addEventListener('pageshow', onFg);

      // Leave room for up to three simulator retry cycles before timing out inside JS.
      timer = window.setTimeout(() => {
        if (settled) return;
        settled = true;
        cleanup();
        rejectPromise(new Error('Timed out waiting for app suspend/resume cycle'));
      }, 180000);

      return { ready, promise };
    };

    const report = {
      stage: spec.invite ? 'pairing' : 'media',
      pair_ok: !spec.invite,
      ok: false,
      image_width: 0,
      image_height: 0,
      video_width: 0,
      video_height: 0,
      video_duration: 0,
      image_origin: '',
      video_origin: '',
      ipc_isolation_ok: null,
      resume_ok: spec.verify_resume ? false : null,
      immersive_check: null,
      resume_trigger: null,
      error: null,
    };

    const verifyDesktopImmersive = async () => {
      const waitTick = (ms = 150) => new Promise((r) => window.setTimeout(r, ms));
      const waitForFullscreen = async (expected, timeoutMs = 1500) => {
        const deadline = Date.now() + timeoutMs;
        let last = await invoke('window_is_fullscreen');
        while (last !== expected && Date.now() < deadline) {
          await waitTick(40);
          last = await invoke('window_is_fullscreen');
        }
        return last;
      };

      const initial = await invoke('window_is_fullscreen');
      const entered = await immersive(true, { orientation: 'landscape' });
      const during = await waitForFullscreen(true);
      const left = await immersive(false);
      const afterLeave = await waitForFullscreen(false);

      // Sequence A: WM makes window full screen -> player enters -> player exits -> window stays full screen.
      await invoke('debug_set_window_fullscreen', { fullscreen: true });
      const preFullscreen = await waitForFullscreen(true);
      const enteredPre = await immersive(true, { orientation: 'landscape' });
      const duringPreFullscreen = await waitForFullscreen(true);
      const leftPre = await immersive(false);
      await waitTick(150);
      const afterPreFullscreen = await invoke('window_is_fullscreen');
      await invoke('debug_set_window_fullscreen', { fullscreen: false });
      const cleanedUp = await waitForFullscreen(false);

      // Sequence B: Player enters full screen -> WM leaves full screen -> player syncs off.
      const observedChanges = [];
      const unsubImmersive = onImmersiveChange((active) => {
        observedChanges.push(Boolean(active));
      });
      await ensureNativeImmersiveSubscription().catch(() => false);
      const enteredSeqB = await immersive(true, { orientation: 'landscape' });
      const duringSeqB = await waitForFullscreen(true);
      await invoke('debug_set_window_fullscreen', { fullscreen: false });
      const afterWmExit = await waitForFullscreen(false);
      const notifyDeadline = Date.now() + 1500;
      while (!observedChanges.includes(false) && Date.now() < notifyDeadline) {
        await waitTick(40);
      }
      unsubImmersive();
      const wmExitNotified = observedChanges.includes(false);

      const ok =
        initial === false &&
        entered?.active === true &&
        during === true &&
        left?.active === false &&
        afterLeave === false &&
        preFullscreen === true &&
        enteredPre?.active === true &&
        duringPreFullscreen === true &&
        leftPre?.active === false &&
        afterPreFullscreen === true &&
        cleanedUp === false &&
        enteredSeqB?.active === true &&
        duringSeqB === true &&
        afterWmExit === false &&
        wmExitNotified === true;
      return {
        ok,
        initial,
        during,
        afterLeave,
        preFullscreen,
        duringPreFullscreen,
        afterPreFullscreen,
        cleanedUp,
        duringSeqB,
        afterWmExit,
        wmExitNotified,
      };
    };

    try {
      if (spec.invite) {
        const current = await rawState().catch(() => null);
        const alreadyPaired =
          Array.isArray(current?.nodes) && current.nodes.some((n) => n.node === spec.machine);
        if (!alreadyPaired) {
          await invoke('media_check_report', {
            report: { ...report, stage: 'pairing', pair_ok: false },
          }).catch(() => {});
          await pair(spec.invite, 'ci-media');
        }
        report.pair_ok = true;
        report.stage = 'media';
        await invoke('media_check_report', {
          report: { ...report, stage: 'media', pair_ok: true },
        }).catch(() => {});
      }

      const [imgTicket, vidTicket] = await Promise.all([
        contentUrl({ machine: spec.machine, path: spec.image_path }),
        contentUrl({ machine: spec.machine, path: spec.video_path }),
      ]);
      report.image_origin = originOf(imgTicket?.url || '');
      report.video_origin = originOf(vidTicket?.url || '');

      const imgResult = await loadImage(imgTicket.url);
      report.image_width = imgResult.width;
      report.image_height = imgResult.height;

      const vidResult = await loadVideo(vidTicket.url, spec.seek_to);
      report.video_width = vidResult.width;
      report.video_height = vidResult.height;
      report.video_duration = vidResult.duration;
      if (typeof vidResult.seekedTime === 'number') {
        report.seeked_time = vidResult.seekedTime;
      }

      if (spec.html_path || spec.svg_path) {
        report.ipc_isolation_ok = await verifyContentIpcIsolation(
          spec.machine,
          spec.html_path,
          spec.svg_path,
        );
      }

      if (spec.verify_immersive) {
        report.immersive_check = await verifyDesktopImmersive();
      }

      const mediaPass =
        report.image_width > 0 &&
        report.image_height > 0 &&
        report.video_width > 0 &&
        report.video_height > 0 &&
        (typeof spec.seek_to !== 'number' ||
          (typeof vidResult.seekedTime === 'number' && Math.abs(vidResult.seekedTime - spec.seek_to) < 5)) &&
        (report.ipc_isolation_ok === null || report.ipc_isolation_ok === true) &&
        (report.immersive_check === null || report.immersive_check.ok === true);
      report.ok = mediaPass;

      if (spec.verify_resume && mediaPass) {
        report.stage = 'resume';
        // Register both native (`tauri://resumed`) and DOM resume listeners and await Tauri
        // listener registration before signaling the simulator harness.
        const resumeWaiter = createAppResumeWaiter();
        await resumeWaiter.ready;
        // Emit intermediate report so the simulator harness knows initial playback succeeded and
        // can now background and foreground the app.
        await invoke('media_check_report', { report: { ...report, resume_ok: false } }).catch(() => {});
        report.resume_trigger = await resumeWaiter.promise;
        // Mint immediately on resume: content_url probes and recovers the loopback listener
        // synchronously under its lock without relying on an arbitrary sleep.
        const [imgAfter, vidAfter] = await Promise.all([
          contentUrl({ machine: spec.machine, path: spec.image_path }),
          contentUrl({ machine: spec.machine, path: spec.video_path }),
        ]);
        const imgRes2 = await loadImage(imgAfter.url);
        const vidRes2 = await loadVideo(vidAfter.url, spec.seek_to);
        report.resume_ok =
          imgRes2.width > 0 && imgRes2.height > 0 && vidRes2.width > 0 && vidRes2.height > 0;
        report.ok = mediaPass && report.resume_ok;
      }
      if (report.ok) {
        report.stage = 'done';
      }
    } catch (err) {
      report.ok = false;
      report.error = err?.message ? String(err.message) : String(err);
    }

    try {
      await invoke('media_check_report', { report });
    } catch {
      // Ignore reporting failures during shutdown.
    }
  }

  function signalReady() {
    if (readySent) return;
    readySent = true;
    if (typeof window !== 'undefined') window.__LEGION_ANDROID__?.ready?.();
    let fired = false;
    const fire = () => {
      if (fired) return;
      fired = true;
      invoke('ready')
        .catch(() => {})
        .finally(() => {
          runConfiguredMediaCheck().catch(() => {});
        });
    };
    if (typeof window !== 'undefined' && typeof window.requestAnimationFrame === 'function') {
      window.requestAnimationFrame(() => window.requestAnimationFrame(fire));
      window.setTimeout(fire, 250);
    } else {
      fire();
    }
  }
  function ensureLocalNetworkPermission() {
    if (typeof window === 'undefined') return Promise.resolve(true);
    const android = window.__LEGION_ANDROID__;
    if (!android || typeof android.requestLocalNetwork !== 'function') {
      return Promise.resolve(true);
    }
    try {
      if (typeof android.hasLocalNetwork === 'function' && android.hasLocalNetwork() === true) {
        return Promise.resolve(true);
      }
      return Promise.resolve(android.requestLocalNetwork()).then(Boolean, () => true);
    } catch {
      return Promise.resolve(true);
    }
  }

  async function rawState() {
    try {
      const base = await invoke('state');
      // The app has no scanner of its own on a computer, but the page can use a camera there.
      if (desktopPlatform && base?.can_scan === false && (await hasCamera())) return { ...base, can_scan: true };
      return base;
    } catch (err) {
      throw formatError(err);
    }
  }

  async function tools(options = {}) {
    try {
      const wireOn = wireTargetFor(options?.on ?? null);
      const result = await invoke('tools', { on: wireOn ?? null });
      const target = machineKey(displayMachineFor(options?.on)) || selectedNode;
      if (target && target !== 'all') {
        clearContentUnsupported([target]);
      }
      return result;
    } catch (err) {
      throw formatError(err);
    }
  }

  async function call(tool, args = {}, options = {}) {
    const { on, onEvent, signal } = options || {};
    const id = `${callPrefix}-${nextCallId++}`;
    const core = tauriCore();
    const wireOn = wireTargetFor(on ?? null);
    const calledLocalPipe =
      hasLocalPipe && (wireOn === LOCAL_PIPE_CONNECTION || wireOn === null);

    // Only for a caller that shows events: a phone never lets go of a channel once it has one.
    const channel =
      typeof onEvent === 'function' && typeof core?.Channel === 'function' ? new core.Channel() : null;
    if (channel) {
      channel.onmessage = (evt) => {
        try {
          const normalizedEvt =
            hasLocalPipe && evt && typeof evt === 'object' && evt.machine === LOCAL_PIPE_CONNECTION
              ? { ...evt, machine: localDisplayName() }
              : evt;
          onEvent(normalizedEvt);
        } catch {
          // Keep receiving events if a view callback throws.
        }
      };
    }

    const onAbort = () => {
      invoke('cancel', { id }).catch(() => {});
    };
    if (signal) {
      if (signal.aborted) {
        throw {
          code: 'cancelled',
          message: 'The call was cancelled.',
          hint: null,
          machine: null,
          details: null,
        };
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }

    try {
      const payload = {
        id,
        tool,
        args: args && typeof args === 'object' ? args : {},
        on: wireOn ?? null,
      };
      if (channel) {
        payload.onEvent = channel;
      }
      const res = await invoke('call', payload);
      const rewritten = rewriteCallResult(tool, res, calledLocalPipe);
      noteCapabilityContact(tool, displayMachineFor(on), rewritten);
      if (followJob) startedJobs(tool, payload.args, rewritten, displayMachineFor(on)).forEach(followJob);
      return rewritten;
    } catch (err) {
      throw formatError(err);
    } finally {
      if (signal) signal.removeEventListener('abort', onAbort);
    }
  }

  // The pipe's own entry before it took this computer's name. A machine stored under the name
  // `local` is listed with its real connection and stays in the list, so it can be forgotten.
  function isRawLocalPipeEntry(n) {
    return n?.node === LOCAL_PIPE_CONNECTION && n?.via === LOCAL_PIPE_CONNECTION;
  }

  /**
   * The connections now that the first machine of `base` answered or gave up, which can take a while.
   * Null when another machine was put first meanwhile, or this one was forgotten.
   */
  async function stillFirst(base) {
    const latest = await rawState().catch(() => base);
    const was = base.nodes[0];
    const is = latest?.nodes?.[0];
    const isPipe = is?.via === LOCAL_PIPE_CONNECTION;
    const same = was.via === LOCAL_PIPE_CONNECTION ? isPipe : !isPipe && is?.node === was.node;
    return same ? latest : null;
  }

  async function state() {
    try {
      const base = await rawState();
      if (!base?.ready || !Array.isArray(base.nodes) || base.nodes.length === 0) {
        selectedNode = '';
        return base;
      }

      if (base.nodes.some((n) => n && n.via === LOCAL_PIPE_CONNECTION)) {
        hasLocalPipe = true;
      }

      await ensureLocalNetworkPermission();

      const primary = base.nodes[0];
      const rawTargetNode = primary.node;
      const primaryIsLocalPipe = primary.via === LOCAL_PIPE_CONNECTION;
      const probeTarget = primaryIsLocalPipe ? LOCAL_PIPE_CONNECTION : rawTargetNode;
      selectedNode = machineKey(primaryIsLocalPipe ? localDisplayName() : rawTargetNode);

      try {
        const [whoami, version] = await Promise.all([
          inTime(call('meta.whoami', {}, { on: probeTarget })),
          inTime(call('meta.version', {}, { on: probeTarget })).catch(() => null),
        ]);
        const latestRaw = await stillFirst(base);
        if (!latestRaw) return state();
        if (!primaryIsLocalPipe && whoami?.node && whoami.node !== rawTargetNode) {
          throw {
            code: 'denied',
            message: `Expected identity from ${rawTargetNode}, but ${whoami.node} answered.`,
            hint: 'Check the connection settings for this machine.',
            machine: rawTargetNode,
            details: { reason: 'node_mismatch', expected: rawTargetNode, actual: whoami.node },
          };
        }
        if (primaryIsLocalPipe && isRealMachineName(whoami?.node)) {
          noteLocalNodeName(whoami.node);
        }
        const resolvedNodeName = primaryIsLocalPipe ? localDisplayName() : rawTargetNode;
        selectedNode = machineKey(resolvedNodeName);
        const nodeNamePending = primaryIsLocalPipe && !localPipeNode;
        const checkedAt = new Date().toISOString();
        const latest = normalizeBackendState(latestRaw);
        const nodes = latest.nodes;
        const currentPrimary = nodes[0];
        const resolvedPrincipal = whoami.principal || currentPrimary.principal;
        const resolvedRole = whoami.role || currentPrimary.role;
        if (isRealMachineName(resolvedNodeName)) {
          writeCachedNodeIdentity(resolvedNodeName, {
            principal: resolvedPrincipal,
            role: resolvedRole,
            tools: Array.isArray(whoami.tools) ? whoami.tools : null,
            checkedAt,
          });
        }
        const normalizedWhoami =
          whoami && typeof whoami === 'object'
            ? {
                ...whoami,
                node: isRealMachineName(whoami.node) ? whoami.node : resolvedNodeName,
              }
            : whoami;
        const enriched = {
          ...currentPrimary,
          node: resolvedNodeName,
          isLocalComputer: primaryIsLocalPipe,
          nodeNamePending,
          principal: resolvedPrincipal,
          role: resolvedRole,
          reachable: true,
          whoamiStale: false,
          roleCheckedAt: checkedAt,
          unreachableError: null,
          version: version?.version || '',
          build: version?.build || null,
          protocol: version?.protocol ?? 1,
          whoami: normalizedWhoami,
        };
        return {
          ...latest,
          nodes: [
            enriched,
            ...nodes.filter(
              (n) =>
                n.node !== resolvedNodeName &&
                n.node !== rawTargetNode &&
                !isRawLocalPipeEntry(n),
            ),
          ],
        };
      } catch (err) {
        const normalized = formatError(err);
        const latestRaw = await stillFirst(base);
        if (!latestRaw) return state();
        const latest = normalizeBackendState(latestRaw);
        if (isPairingError(normalized)) {
          return {
            ...latest,
            error: normalized,
          };
        }
        const currentPrimary = latestRaw.nodes[0];
        // Selected machine did not answer: keep it selected and mark it unreachable with its
        // last known role ("as of <when>"), never substituting another node's identity.
        const resolvedNodeName = primaryIsLocalPipe ? localDisplayName() : rawTargetNode;
        selectedNode = machineKey(resolvedNodeName);
        const nodeNamePending = primaryIsLocalPipe && !localPipeNode;
        const cached = isRealMachineName(resolvedNodeName)
          ? readCachedNodeIdentity(resolvedNodeName)
          : null;
        const lastRole =
          cached?.role || (currentPrimary.role && currentPrimary.role !== 'unknown' ? currentPrimary.role : null);
        const lastPrincipal = cached?.principal || currentPrimary.principal || '';
        const checkedAt = cached?.checkedAt || currentPrimary.role_checked_at || null;
        const offlinePrimary = {
          ...currentPrimary,
          node: resolvedNodeName,
          isLocalComputer: primaryIsLocalPipe,
          nodeNamePending,
          principal: lastPrincipal,
          role: lastRole || currentPrimary.role || 'unknown',
          reachable: false,
          whoamiStale: true,
          roleCheckedAt: checkedAt,
          unreachableError: normalized,
          whoami: lastRole
            ? {
                node: resolvedNodeName,
                principal: lastPrincipal,
                role: lastRole,
                tools: Array.isArray(cached?.tools) ? cached.tools : null,
                stale: true,
              }
            : null,
        };
        const restNodes = latest.nodes.filter(
          (n) =>
            n.node !== resolvedNodeName &&
            n.node !== rawTargetNode &&
            !isRawLocalPipeEntry(n),
        );
        return {
          ...latest,
          nodes: [offlinePrimary, ...restNodes],
        };
      }
    } finally {
      signalReady();
    }
  }

  async function deviceName() {
    if (
      typeof window !== 'undefined' &&
      window.__LEGION_ANDROID__ &&
      typeof window.__LEGION_ANDROID__.deviceModel === 'function'
    ) {
      const model = String(window.__LEGION_ANDROID__.deviceModel() || '').trim();
      if (model) return model;
    }
    try {
      const name = await invoke('device_name');
      return typeof name === 'string' ? name : '';
    } catch {
      return '';
    }
  }

  async function pair(inviteText, name, options = {}) {
    const { signal } = options || {};
    const cancelledError = () => ({
      code: 'cancelled',
      message: 'Pairing was cancelled.',
      hint: null,
      machine: null,
      details: { sent: false },
    });
    if (signal?.aborted) {
      throw cancelledError();
    }
    const granted = await ensureLocalNetworkPermission();
    if (!granted) {
      throw {
        code: 'denied',
        message: 'Local network permission was denied.',
        hint: 'Allow local network access for Legion in Android Settings to connect to machines on your LAN or Tailscale.',
        machine: null,
        details: null,
      };
    }
    if (signal?.aborted) {
      throw cancelledError();
    }
    const onAbort = () => {
      invoke('cancel_pair').catch(() => {});
    };
    if (signal) {
      signal.addEventListener('abort', onAbort, { once: true });
    }
    try {
      const paired = await invoke('pair', { invite: inviteText, name: name || null });
      clearUnsupportedContentMachines();
      const next = await state();
      return {
        ...next,
        last_paired: paired?.last_paired || next?.last_paired || null,
      };
    } catch (err) {
      throw normalizeError(err);
    } finally {
      if (signal) signal.removeEventListener('abort', onAbort);
    }
  }

  async function restorePairing(inviteText, existingPrincipal, name, options = {}) {
    const { signal } = options || {};
    const cancelledError = () => ({
      code: 'cancelled',
      message: 'Restoring pairing was cancelled.',
      hint: null,
      machine: null,
      details: { sent: false },
    });
    if (signal?.aborted) {
      throw cancelledError();
    }
    const granted = await ensureLocalNetworkPermission();
    if (!granted) {
      throw {
        code: 'denied',
        message: 'Local network permission was denied.',
        hint: 'Allow local network access for Legion in Android Settings to connect to machines on your LAN or Tailscale.',
        machine: null,
        details: null,
      };
    }
    if (signal?.aborted) {
      throw cancelledError();
    }
    const onAbort = () => {
      invoke('cancel_pair').catch(() => {});
    };
    if (signal) {
      signal.addEventListener('abort', onAbort, { once: true });
    }
    try {
      const restored = await invoke('restore_pairing', {
        invite: inviteText,
        existingPrincipal,
        name: name || null,
      });
      clearUnsupportedContentMachines();
      const next = await state();
      return {
        ...next,
        last_paired: restored?.last_paired || next?.last_paired || null,
      };
    } catch (err) {
      throw normalizeError(err);
    } finally {
      if (signal) signal.removeEventListener('abort', onAbort);
    }
  }

  async function learn() {
    try {
      const res = await invoke('learn');
      if (Array.isArray(res?.report?.added) && res.report.added.length > 0) {
        clearUnsupportedContentMachines();
      }
      if (!hasLocalPipe || !res || typeof res !== 'object') return res;
      const display = localDisplayName();
      const mapHop = (name) => (name === LOCAL_PIPE_CONNECTION ? display : name);
      const isSelf = (name) =>
        name === LOCAL_PIPE_CONNECTION ||
        name === PENDING_LOCAL_MACHINE_NAME ||
        Boolean(localPipeNode && name === localPipeNode);
      const report =
        res.report && typeof res.report === 'object'
          ? {
              ...res.report,
              introducer: mapHop(res.report.introducer),
              ...(Array.isArray(res.report.introducers)
                ? { introducers: res.report.introducers.map(mapHop) }
                : {}),
              ...(Array.isArray(res.report.rejected_details)
                ? {
                    rejected_details: res.report.rejected_details
                      .filter((r) => r && !isSelf(r.machine))
                      .map((r) =>
                        r.reported_by === LOCAL_PIPE_CONNECTION
                          ? { ...r, reported_by: display }
                          : r,
                      ),
                  }
                : {}),
              ...(Array.isArray(res.report.disagreement_details)
                ? {
                    disagreement_details: res.report.disagreement_details
                      .filter((d) => d && !isSelf(d.machine))
                      .map((d) => ({
                        ...d,
                        reports: Array.isArray(d.reports)
                          ? d.reports.map((r) =>
                              r && r.reported_by === LOCAL_PIPE_CONNECTION
                                ? { ...r, reported_by: display }
                                : r,
                            )
                          : d.reports,
                      })),
                  }
                : {}),
            }
          : res.report;
      const nextState = res.state ? normalizeBackendState(res.state) : res.state;
      return { ...res, report, state: nextState };
    } catch (err) {
      throw formatError(err);
    }
  }

  async function acceptIdentityChange(node, fingerprints) {
    try {
      await invoke('accept_identity_change', {
        node,
        fingerprints: Array.isArray(fingerprints) ? fingerprints : [],
      });
      clearUnsupportedContentMachines();
      return await state();
    } catch (err) {
      throw formatError(err);
    }
  }

  async function dismissIdentityChange(node) {
    try {
      await invoke('dismiss_identity_change', { node });
      return await state();
    } catch (err) {
      throw formatError(err);
    }
  }

  async function unpair(node) {
    try {
      const res = await invoke('unpair', { node });
      clearUnsupportedContentMachines();
      return res;
    } catch (err) {
      throw formatError(err);
    }
  }

  async function selectNode(node) {
    try {
      await invoke('select_node', { node: wireTargetFor(node) });
      selectedNode = machineKey(displayMachineFor(node));
      return await state();
    } catch (err) {
      throw formatError(err);
    }
  }

  async function repairStore() {
    try {
      const result = await invoke('repair_store');
      clearUnsupportedContentMachines();
      const nextState = await state();
      return {
        archived_to: result?.archived_to || '',
        message: result?.message || '',
        state: nextState,
      };
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function invalidateSessions() {
    try {
      await invoke('invalidate_sessions');
      clearUnsupportedContentMachines();
    } catch {
      // Best-effort teardown on resume; subsequent calls still reconnect on error.
    }
  }

  async function scanInvite() {
    if (desktopPlatform && (await hasCamera())) {
      const { scanWithCamera } = await import('../views/scan.js');
      return scanWithCamera({
        readFrame: (frame) => invoke('scan_invite_frame', frame),
        openImage: scanNatively,
      });
    }
    return scanNatively();
  }

  async function scanNatively() {
    try {
      const reply = await invoke('scan_invite');
      if (typeof reply === 'string') return reply;
      return reply?.invite || reply?.content || '';
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function updateState() {
    try {
      return await invoke('update_state');
    } catch (err) {
      throw normalizeError(err);
    }
  }

  function watchUpdates(onState) {
    const core = tauriCore();
    if (!core || typeof core.Channel !== 'function' || typeof onState !== 'function') {
      return () => {};
    }
    let active = true;
    const channel = new core.Channel();
    channel.onmessage = (st) => {
      if (!active) return;
      try {
        onState(st);
      } catch {
        // Ignore view callback errors.
      }
    };
    invoke('update_watch', { onState: channel }).catch(() => {});
    return () => {
      active = false;
    };
  }

  async function checkUpdates() {
    try {
      return await invoke('update_check');
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function installUpdate(options = {}) {
    try {
      if (options?.confirmInterrupt) {
        return await invoke('update_install', { confirmInterrupt: true });
      }
      return await invoke('update_install');
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function setAutoUpdate(enabled) {
    try {
      return await invoke('update_set_auto', { enabled: Boolean(enabled) });
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function dismissUpdateNotice() {
    try {
      return await invoke('update_dismiss_notice');
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function maybeAutoInstall(trigger = 'startup') {
    try {
      return await invoke('update_maybe_auto_install', { trigger });
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function contentUrl(req = {}) {
    const { machine, path, download = false, signal } = req || {};
    if (signal?.aborted) {
      throw {
        code: 'cancelled',
        message: 'The content request was cancelled.',
        hint: null,
        machine: machine || null,
        details: null,
      };
    }
    try {
      const result = await invoke('content_url', {
        machine: wireTargetFor(machine) || '',
        path: path || '',
        download: Boolean(download),
      });
      clearContentUnsupported([displayMachineFor(machine) || selectedNode]);
      if (signal?.aborted) {
        if (result?.url) {
          invoke('content_revoke', { url: String(result.url) }).catch(() => {});
        }
        throw {
          code: 'cancelled',
          message: 'The content request was cancelled.',
          hint: null,
          machine: machine || null,
          details: null,
        };
      }
      return result;
    } catch (err) {
      const normalized = formatError(err);
      if (marksContentUnsupported(normalized)) {
        // Only the machine asked: an error can name another machine (a relay, or whatever a
        // relay claims), and that says nothing about what this machine serves.
        markContentUnsupported(displayMachineFor(machine) || selectedNode);
      }
      throw normalized;
    }
  }

  async function contentStatus(url) {
    try {
      return await invoke('content_status', { url: String(url || '') });
    } catch {
      return null;
    }
  }

  async function revokeContentUrl(url) {
    const raw = String(url || '').trim();
    if (!raw) return false;
    try {
      return Boolean(await invoke('content_revoke', { url: raw }));
    } catch {
      return false;
    }
  }

  async function download(req = {}) {
    const { machine, path, name, size, mime } = req || {};
    try {
      return await invoke('transfer_download', {
        machine: wireTargetFor(machine) || '',
        path: path || '',
        name: name ?? null,
        size: typeof size === 'number' && Number.isFinite(size) ? size : null,
        mime: mime ?? null,
      });
    } catch (err) {
      throw formatError(err);
    }
  }

  async function pickUploads() {
    try {
      const picked = await invoke('transfer_pick_uploads');
      return Array.isArray(picked) ? picked : [];
    } catch (err) {
      throw formatError(err);
    }
  }

  async function upload(req = {}) {
    const { machine, dir, handles } = req || {};
    try {
      return await invoke('transfer_upload', {
        machine: wireTargetFor(machine) || '',
        dir: dir || '',
        handles: Array.isArray(handles) ? handles : null,
      });
    } catch (err) {
      throw formatError(err);
    }
  }

  async function openExternally(req = {}) {
    const { machine, path, name, size, mime } = req || {};
    try {
      return await invoke('transfer_open_externally', {
        machine: wireTargetFor(machine) || '',
        path: path || '',
        name: name ?? null,
        size: typeof size === 'number' && Number.isFinite(size) ? size : null,
        mime: mime ?? null,
      });
    } catch (err) {
      throw formatError(err);
    }
  }

  // Shows a file or folder on this computer in the file manager with the item selected. Desktop
  // only: files on other machines have no folder here.
  async function revealLocalFile(req = {}) {
    const { machine, path } = req || {};
    try {
      return await invoke('reveal_local_file', {
        machine: wireTargetFor(machine) || '',
        path: path || '',
      });
    } catch (err) {
      throw formatError(err);
    }
  }

  async function transfers() {
    try {
      const list = await invoke('transfers');
      return Array.isArray(list) ? list.map(normalizeTransferItem) : [];
    } catch (err) {
      throw formatError(err);
    }
  }

  async function transferControl(id, action) {
    try {
      return normalizeTransferItem(await invoke('transfer_control', { id, action }));
    } catch (err) {
      throw formatError(err);
    }
  }

  async function openTransfer(id) {
    try {
      const res = await invoke('open_transfer', { id });
      if (hasLocalPipe && res?.viewer?.machine === LOCAL_PIPE_CONNECTION) {
        return { ...res, viewer: { ...res.viewer, machine: localDisplayName() } };
      }
      return res;
    } catch (err) {
      throw formatError(err);
    }
  }

  async function showTransferInFolder(id) {
    try {
      return await invoke('show_transfer_in_folder', { id });
    } catch (err) {
      throw formatError(err);
    }
  }

  function onTransferEvent(listener) {
    const core = tauriCore();
    if (!core || typeof core.Channel !== 'function' || typeof listener !== 'function') {
      return () => {};
    }
    let active = true;
    let watcherId = null;
    let unwatchSent = false;
    const channel = new core.Channel();
    channel.onmessage = (list) => {
      if (!active) return;
      try {
        const normalized = Array.isArray(list) ? list.map(normalizeTransferItem) : [];
        listener(normalized);
      } catch {
        // Keep receiving queue updates if a view callback throws.
      }
    };
    const releaseWatcher = () => {
      active = false;
      if (unwatchSent || watcherId == null) return;
      unwatchSent = true;
      const id = watcherId;
      invoke('transfer_unwatch', { watcherId: id }).catch(() => {});
    };
    const onUnload = () => {
      releaseWatcher();
    };
    if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
      window.addEventListener('pagehide', onUnload);
      window.addEventListener('beforeunload', onUnload);
    }
    invoke('transfer_watch', { onEvent: channel })
      .then((id) => {
        if (typeof id === 'number') {
          watcherId = id;
          if (!active) releaseWatcher();
        }
      })
      .catch(() => {});
    return () => {
      if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
        window.removeEventListener('pagehide', onUnload);
        window.removeEventListener('beforeunload', onUnload);
      }
      releaseWatcher();
    };
  }

  async function transferSettings() {
    try {
      return await invoke('transfer_settings');
    } catch (err) {
      throw normalizeError(err);
    }
  }

  async function setTransferSettings(req = {}) {
    try {
      return await invoke('transfer_set_settings', {
        wifiOnlyLarge: Boolean(req?.wifi_only_large ?? req?.wifiOnlyLarge),
      });
    } catch (err) {
      throw normalizeError(err);
    }
  }

  let desktopImmersiveActive = false;
  const immersiveListeners = new Set();
  const windowHiddenListeners = new Set();
  let nativeImmersiveUnlisten = null;
  let nativeImmersiveReady = null;
  let nativeImmersiveToken = null;
  let nativeWindowHiddenUnlisten = null;
  let nativeWindowHiddenReady = null;
  let nativeWindowHiddenToken = null;

  function notifyImmersiveListeners(active) {
    for (const listener of immersiveListeners) {
      try {
        listener(Boolean(active));
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function notifyWindowHiddenListeners() {
    if (desktopImmersiveActive) {
      desktopImmersiveActive = false;
      notifyImmersiveListeners(false);
    }
    for (const listener of windowHiddenListeners) {
      try {
        listener();
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function ensureNativeWindowHiddenSubscription() {
    if (nativeWindowHiddenReady) return nativeWindowHiddenReady;
    const ev = tauriEvent();
    if (!ev) return Promise.resolve(false);
    const token = {};
    nativeWindowHiddenToken = token;
    const onHidden = () => {
      notifyWindowHiddenListeners();
    };
    nativeWindowHiddenReady = Promise.resolve(ev.listen('legion://window-hidden', onHidden))
      .catch(() => null)
      .then((unlisten) => {
        if (typeof unlisten !== 'function') return false;
        if (nativeWindowHiddenToken !== token || windowHiddenListeners.size === 0) {
          try {
            const res = unlisten();
            if (res && typeof res.catch === 'function') res.catch(() => {});
          } catch {
            // Best-effort cleanup.
          }
          return false;
        }
        nativeWindowHiddenUnlisten = unlisten;
        return true;
      });
    return nativeWindowHiddenReady;
  }

  function teardownNativeWindowHiddenSubscription() {
    nativeWindowHiddenToken = null;
    nativeWindowHiddenReady = null;
    const unlisten = nativeWindowHiddenUnlisten;
    nativeWindowHiddenUnlisten = null;
    if (typeof unlisten === 'function') {
      try {
        const res = unlisten();
        if (res && typeof res.catch === 'function') res.catch(() => {});
      } catch {
        // Best-effort cleanup.
      }
    }
  }

  function onWindowHidden(listener) {
    if (typeof listener !== 'function') return () => {};
    windowHiddenListeners.add(listener);
    if (currentImmersiveCap().mode === 'desktop') {
      ensureNativeWindowHiddenSubscription().catch(() => {});
    }
    return () => {
      windowHiddenListeners.delete(listener);
      if (windowHiddenListeners.size === 0) {
        teardownNativeWindowHiddenSubscription();
      }
    };
  }

  function ensureNativeImmersiveSubscription() {
    if (nativeImmersiveReady) return nativeImmersiveReady;
    const ev = tauriEvent();
    if (!ev) return Promise.resolve(false);
    const token = {};
    nativeImmersiveToken = token;
    const onChanged = (event) => {
      const next = Boolean(event?.payload);
      if (!next && desktopImmersiveActive) {
        desktopImmersiveActive = false;
        notifyImmersiveListeners(false);
      }
    };
    nativeImmersiveReady = Promise.resolve(ev.listen('legion://immersive-changed', onChanged))
      .catch(() => null)
      .then((unlisten) => {
        if (typeof unlisten !== 'function') return false;
        if (nativeImmersiveToken !== token || immersiveListeners.size === 0) {
          try {
            const res = unlisten();
            if (res && typeof res.catch === 'function') res.catch(() => {});
          } catch {
            // Best-effort cleanup.
          }
          return false;
        }
        nativeImmersiveUnlisten = unlisten;
        return true;
      });
    return nativeImmersiveReady;
  }

  function teardownNativeImmersiveSubscription() {
    nativeImmersiveToken = null;
    nativeImmersiveReady = null;
    const unlisten = nativeImmersiveUnlisten;
    nativeImmersiveUnlisten = null;
    if (typeof unlisten === 'function') {
      try {
        const res = unlisten();
        if (res && typeof res.catch === 'function') res.catch(() => {});
      } catch {
        // Best-effort cleanup.
      }
    }
  }

  function androidBridge() {
    if (typeof window === 'undefined') return null;
    const bridge = window.__LEGION_ANDROID__;
    return bridge && typeof bridge.setImmersive === 'function' ? bridge : null;
  }

  function iosImmersiveHandler() {
    if (typeof window === 'undefined') return null;
    const handler = window.webkit?.messageHandlers?.legionImmersive;
    return handler && typeof handler.postMessage === 'function' ? handler : null;
  }

  function iosAudioHandler() {
    if (typeof window === 'undefined') return null;
    const handler = window.webkit?.messageHandlers?.legionAudio;
    return handler && typeof handler.postMessage === 'function' ? handler : null;
  }

  function currentImmersiveCap() {
    return detectAppImmersiveCapability({
      hasAndroidBridge: Boolean(androidBridge()),
      isAndroid: androidPlatform,
      hasIosHandler: Boolean(iosImmersiveHandler()),
      isIos: iosPlatform,
      hasTauriCore: Boolean(tauriCore()),
    });
  }

  function canImmersive() {
    return currentImmersiveCap().supported;
  }

  async function immersive(on, options = {}) {
    const active = Boolean(on);
    const orientation = typeof options?.orientation === 'string' ? options.orientation : 'none';
    const cap = currentImmersiveCap();

    if (cap.mode === 'android') {
      const android = androidBridge();
      const ok = await Promise.resolve(android.setImmersive(active, orientation)).catch(() => false);
      return { active: Boolean(ok), mode: 'android' };
    }

    if (cap.mode === 'ios') {
      const ios = iosImmersiveHandler();
      try {
        ios.postMessage({ type: 'immersive', on: active, orientation });
        return { active, mode: 'ios' };
      } catch {
        return { active: false, mode: 'ios' };
      }
    }

    if (cap.mode !== 'desktop') {
      return { active: false, mode: 'none' };
    }

    try {
      const res = await invoke('window_set_immersive', { on: active });
      desktopImmersiveActive = Boolean(res?.active);
      return {
        active: desktopImmersiveActive,
        fullscreen: Boolean(res?.fullscreen),
        mode: 'desktop',
      };
    } catch {
      desktopImmersiveActive = false;
      return { active: false, fullscreen: false, mode: 'desktop' };
    }
  }

  function onImmersiveChange(listener) {
    if (typeof listener !== 'function') return () => {};
    immersiveListeners.add(listener);
    const isDesktop = currentImmersiveCap().mode === 'desktop';
    let onResize = null;
    if (isDesktop) {
      if (tauriEvent()) {
        ensureNativeImmersiveSubscription().catch(() => {});
      } else if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
        onResize = () => {
          if (!desktopImmersiveActive) return;
          invoke('window_is_fullscreen')
            .then((fs) => {
              if (desktopImmersiveActive && fs === false) {
                desktopImmersiveActive = false;
                invoke('window_set_immersive', { on: false }).catch(() => {});
                notifyImmersiveListeners(false);
              }
            })
            .catch(() => {});
        };
        window.addEventListener('resize', onResize);
      }
    }
    return () => {
      immersiveListeners.delete(listener);
      if (immersiveListeners.size === 0) {
        teardownNativeImmersiveSubscription();
      }
      if (onResize && typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
        window.removeEventListener('resize', onResize);
      }
    };
  }

  async function keepScreenOn(on) {
    const active = Boolean(on);
    const cap = currentImmersiveCap();
    if (cap.mode === 'android') {
      const android = androidBridge();
      if (typeof android?.setKeepScreenOn === 'function') {
        try {
          const result = await Promise.resolve(android.setKeepScreenOn(active));
          return result === undefined ? false : Boolean(result);
        } catch {
          return false;
        }
      }
      return false;
    }
    if (cap.mode === 'ios') {
      const ios = iosImmersiveHandler();
      try {
        ios.postMessage({ type: 'keep_screen_on', on: active });
        return active;
      } catch {
        return false;
      }
    }
    if (cap.mode === 'desktop') {
      try {
        return Boolean(await invoke('set_keep_screen_on', { on: active }));
      } catch {
        return false;
      }
    }
    return false;
  }

  function haptic(kind) {
    if (kind !== 'tick' && kind !== 'tap') return;
    const cap = currentImmersiveCap();
    if (cap.mode === 'android') {
      const android = androidBridge();
      if (typeof android?.haptic === 'function') {
        try {
          android.haptic(kind);
        } catch {
          // Best-effort tactile feedback.
        }
      }
      return;
    }
    if (cap.mode === 'ios') {
      const ios = iosImmersiveHandler();
      if (ios) {
        try {
          ios.postMessage({ type: 'haptic', kind });
        } catch {
          // Best-effort tactile feedback.
        }
      }
    }
  }

  // Says when a job started here ends while the person is elsewhere.
  const followJob = desktopPlatform
    ? createJobWatch({
        status: (job) => call('job.status', { id: job.id }, { on: job.machine }),
        notify: (news) => invoke('notify', news),
      })
    : null;
  if (desktopPlatform && tauriEvent()) {
    connectDesktopShell({ invoke, listen: (name, handler) => tauriEvent().listen(name, handler) });
  }

  const link = {
    kind: 'app',
    // Known here, so that a small window does not make a phone of a computer.
    deviceNoun: desktopPlatform ? 'computer' : null,
    supportsContent: true,
    supportsContentFor,
    onContentSupportChange,
    getLocalMachineName: () => localPipeNode,
    isLocalMachine: (name) => isLocalTargetName(name),
    setLocalMachineName: (name) => noteLocalNodeName(name),
    state,
    tools,
    call,
    deviceName,
    pair,
    restorePairing,
    unpair,
    selectNode,
    learn,
    acceptIdentityChange,
    dismissIdentityChange,
    repairStore,
    invalidateSessions,
    onAppResume,
    onAppSuspend,
    isAppSuspended,
    scanInvite,
    updateState,
    watchUpdates,
    checkUpdates,
    installUpdate,
    setAutoUpdate,
    dismissUpdateNotice,
    maybeAutoInstall,
    contentUrl,
    contentStatus,
    revokeContentUrl,
    download,
    transfers,
    transferControl,
    openTransfer,
    showTransferInFolder,
    onTransferEvent,
    transferSettings,
    setTransferSettings,
    immersive,
    canImmersive,
    onImmersiveChange,
    onWindowHidden,
    keepScreenOn,
  };

  // On Android, background music runs in a native Media3 MediaSessionService over a private
  // LocalSocket bridge so songs keep advancing with the screen off and lock-screen controls work.
  if (androidPlatform && Boolean(tauriCore())) {
    const audioStateListeners = new Set();
    let audioStateUnlisten = null;
    let audioStateReady = null;
    let audioStateToken = null;

    const ensureAudioStateSubscription = () => {
      if (audioStateReady) return audioStateReady;
      const ev = tauriEvent();
      if (!ev) return Promise.resolve(false);
      const token = {};
      audioStateToken = token;
      const onUpdate = (event) => {
        const payload = event?.payload;
        if (!payload || typeof payload !== 'object') return;
        for (const fn of audioStateListeners) {
          try {
            fn(payload);
          } catch {
            // Keep notifying remaining listeners.
          }
        }
      };
      audioStateReady = Promise.resolve(ev.listen('legion://audio-state', onUpdate))
        .catch(() => null)
        .then((unlisten) => {
          if (typeof unlisten !== 'function') return false;
          if (audioStateToken !== token || audioStateListeners.size === 0) {
            try {
              const res = unlisten();
              if (res && typeof res.catch === 'function') res.catch(() => {});
            } catch {
              // Best-effort cleanup.
            }
            return false;
          }
          audioStateUnlisten = unlisten;
          return true;
        });
      return audioStateReady;
    };

    const teardownAudioStateSubscription = () => {
      audioStateToken = null;
      audioStateReady = null;
      const unlisten = audioStateUnlisten;
      audioStateUnlisten = null;
      if (typeof unlisten === 'function') {
        try {
          const res = unlisten();
          if (res && typeof res.catch === 'function') res.catch(() => {});
        } catch {
          // Best-effort cleanup.
        }
      }
    };

    link.nativeAudio = {
      async loadQueue(payload = {}) {
        try {
          return await invoke('audio_load_queue', {
            payload: {
              ...payload,
              machine: wireTargetFor(payload?.machine) || payload?.machine || '',
            },
          });
        } catch (err) {
          throw formatError(err);
        }
      },
      async command(action, payload = {}) {
        try {
          return await invoke('audio_command', { action: String(action || ''), payload });
        } catch (err) {
          throw formatError(err);
        }
      },
      async setModes(payload = {}) {
        try {
          return await invoke('audio_set_modes', { payload });
        } catch (err) {
          throw formatError(err);
        }
      },
      async dismiss() {
        try {
          return await invoke('audio_dismiss');
        } catch (err) {
          throw formatError(err);
        }
      },
      async getState() {
        try {
          return await invoke('audio_state');
        } catch {
          return { loaded: false };
        }
      },
      onState(listener) {
        if (typeof listener !== 'function') return () => {};
        audioStateListeners.add(listener);
        ensureAudioStateSubscription().catch(() => {});
        return () => {
          audioStateListeners.delete(listener);
          if (audioStateListeners.size === 0) {
            teardownAudioStateSubscription();
          }
        };
      },
    };
  }

  // On iOS/iPadOS, wire AVAudioSession (.playback), MPNowPlayingInfoCenter, MPRemoteCommandCenter,
  // and interruption/route-change callbacks through the origin-scoped `legionAudio` message handler.
  if (iosPlatform && Boolean(iosAudioHandler())) {
    const iosRemoteListeners = new Set();
    const postIosAudio = (msg) => {
      const handler = iosAudioHandler();
      if (!handler) return;
      try {
        handler.postMessage(msg);
      } catch {
        // Ignore if WebView message handler is unavailable.
      }
    };
    const installDispatch = () => {
      if (typeof window === 'undefined') return;
      window.__LEGION_IOS_AUDIO_DISPATCH__ = (cmd) => {
        if (!cmd || typeof cmd !== 'object') return;
        for (const fn of iosRemoteListeners) {
          try {
            fn(cmd);
          } catch {
            // Keep notifying remaining listeners.
          }
        }
      };
    };

    link.iosAudio = {
      activateSession() {
        postIosAudio({ type: 'activate' });
      },
      updateNowPlaying(info = {}) {
        postIosAudio({ type: 'now_playing', ...info });
      },
      updatePlaybackState(info = {}) {
        postIosAudio({ type: 'playback_state', ...info });
      },
      clearNowPlaying() {
        postIosAudio({ type: 'clear' });
      },
      onRemoteCommand(listener) {
        if (typeof listener !== 'function') return () => {};
        iosRemoteListeners.add(listener);
        installDispatch();
        return () => {
          iosRemoteListeners.delete(listener);
          if (iosRemoteListeners.size === 0 && typeof window !== 'undefined') {
            delete window.__LEGION_IOS_AUDIO_DISPATCH__;
          }
        };
      },
    };
  }

  // Tactile feedback exists only on Android and iOS/iPadOS; leave it absent on desktop.
  if (typeof androidBridge()?.haptic === 'function' || Boolean(iosImmersiveHandler())) {
    link.haptic = haptic;
  }

  // On Android, expose native Picture-in-Picture controls over the origin-scoped bridge.
  if (androidPlatform && typeof androidBridge()?.setPipConfig === 'function') {
    link.nativePip = {
      hasPip() {
        const android = androidBridge();
        return Boolean(android && typeof android.hasPip === 'function' && android.hasPip());
      },
      sync(config = {}) {
        const android = androidBridge();
        if (android && typeof android.setPipConfig === 'function') {
          android.setPipConfig(config);
        }
      },
      async enter() {
        const android = androidBridge();
        if (!android || typeof android.enterPip !== 'function') return false;
        try {
          return Boolean(await Promise.resolve(android.enterPip()));
        } catch {
          return false;
        }
      },
      ackDismiss() {
        const android = androidBridge();
        if (android && typeof android.ackPipDismiss === 'function') {
          android.ackPipDismiss();
        }
      },
      onSupportChange(listener) {
        if (typeof listener !== 'function' || typeof window === 'undefined') return () => {};
        const handler = (ev) => listener(Boolean(ev?.detail?.supported));
        window.addEventListener('legion:pip-support', handler);
        return () => window.removeEventListener('legion:pip-support', handler);
      },
      onChange(listener) {
        if (typeof listener !== 'function' || typeof window === 'undefined') return () => {};
        const handler = (ev) => {
          const detail = ev?.detail || {};
          listener({ active: Boolean(detail.active), dismissed: Boolean(detail.dismissed) });
        };
        window.addEventListener('legion:pip-change', handler);
        return () => window.removeEventListener('legion:pip-change', handler);
      },
      onAction(listener) {
        if (typeof listener !== 'function' || typeof window === 'undefined') return () => {};
        const handler = (ev) => {
          const action = String(ev?.detail?.action || '');
          if (action) listener({ action });
        };
        window.addEventListener('legion:pip-action', handler);
        return () => window.removeEventListener('legion:pip-action', handler);
      },
    };
  }

  // Files handed to Legion from outside: shared by another app on a phone or tablet, dropped on the
  // window or opened with Legion on a computer. The share screen takes them from here.
  if ((androidPlatform || iosPlatform || desktopPlatform) && Boolean(tauriCore())) {
    const shareCall = (command, args) =>
      invoke(command, args).catch((err) => {
        throw formatError(err);
      });
    link.share = {
      // Said in another way than what an app on a phone gave away.
      ownFiles: desktopPlatform,
      pending: async () => {
        const held = await shareCall('share_pending');
        if (!held?.id) return null;
        if (held.sent || !desktopPlatform) return held;
        // Files dropped while a folder is open are most likely meant for it.
        const open = parseRoute(window.location.hash);
        const folder = open.section === 'files' && open.view === 'folder' && open.machine && open.path;
        return folder ? { ...held, shortcutMachine: open.machine, shortcutDir: open.path } : held;
      },
      send: ({ id, machine, dir } = {}) =>
        shareCall('share_send', { id: id || '', machine: wireTargetFor(machine) || '', dir: dir || '' }),
      discard: (id) => shareCall('share_discard', { id: id || '' }),
      watch(listener) {
        const ev = tauriEvent();
        if (!ev || typeof listener !== 'function') return () => {};
        let active = true;
        let unlisten = null;
        Promise.resolve(ev.listen('legion://share', () => active && listener()))
          .then((fn) => {
            if (active) unlisten = fn;
            else if (typeof fn === 'function') Promise.resolve().then(fn).catch(() => {});
          })
          .catch(() => {});
        return () => {
          active = false;
          if (typeof unlisten === 'function') Promise.resolve().then(unlisten).catch(() => {});
        };
      },
      // iOS has no way back to the app the share came from but the person's own.
      leave: () => window.__LEGION_ANDROID__?.leaveApp?.(),
    };
  }

  link.pickUploads = pickUploads;
  link.upload = upload;
  link.openExternally = openExternally;
  if (!iosPlatform && !androidPlatform) {
    link.revealLocalFile = revealLocalFile;
  }

  return link;
}
