// Legion interface entry point: startup, hash routing, settings, gestures, polling, and shell.

import { html, render, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.js';
import { JumpButton, JumpDialog, jumpShortcut } from './views/jump.js';
import { Icon, IconSprite } from './icons.js';
import { findActionById, hasManageScreen } from './lib/actions.js';
import {
  formatMachinesHeaderSubtitle,
  friendlyJobName,
  machineRefused,
} from './lib/activity.js';
import { createCache } from './lib/cache.js';
import { withLimits } from './lib/call-limit.js';
import { allowedOn, createCapabilitiesStore, isSameAccess } from './lib/capabilities.js';
import { isAnswerLost, isCutOff, isPairingError, plainErrorMessage } from './lib/errors.js';
import {
  ACTION_TIMEOUT_MS,
  callWithTimeout,
  hydrateFleetCache,
  isOn,
  machineDot,
  pickShown,
  refreshFleetProgressive,
  serializeFleetCache,
} from './lib/fleet.js';
import { formatMachineStateLine, recordFleetLoad } from './lib/machine-monitor.js';
import {
  filesFallbackBackRoute,
  folderDisplayName,
  parentFilePath,
  selectAllEntries,
  selectAllLabel,
  selectionSummary,
  toggleSelection,
} from './lib/files.js';
import { readSortPreference, writeSortPreference } from './lib/files-store.js';
import { createFolderChangesStore } from './lib/folder-changes.js';
import { formatBytes, formatRelativeTime } from './lib/format.js';
import {
  isLocalConnectionName,
  isPendingLocalName,
  isRealMachineName,
  LOCAL_PIPE_CONNECTION,
  migrateLocalMachineStorage,
  PENDING_LOCAL_MACHINE_NAME,
} from './lib/local-machine.js';
import { createPairingController } from './lib/pairing.js';
import { createMusicController } from './lib/music-controller.js';
import {
  createForegroundResumeController,
  isForegroundVisible,
  subscribeForegroundVisibility,
} from './lib/resume.js';
import { keepFocus } from './lib/focus.js';
import { useWide } from './lib/layout.js';
import { createThumbCache } from './lib/thumb-cache.js';
import { followTransfers } from './lib/transfers.js';
import {
  classifyHorizontalSwipe,
  EDGE_BACK_ZONE_PX,
  guardPresses,
  hasNativeEdgeBack,
  shouldIgnoreSwipeTarget,
  stepTab,
} from './lib/gestures.js';
import {
  extractHashToken,
  filesRouteOf,
  MACHINE_TABS,
  parseRoute,
  ROOT_SECTIONS,
  routeHref,
  scrollPlace,
} from './lib/route.js';
import {
  applySettingsToRoot,
  detectDeviceNoun,
  formatPairSyncNotice,
  readSettings,
  settingsPageTitle,
  writeSettings,
} from './lib/settings.js';
import {
  ERROR_RETRY_INTERVAL_MS,
  PERIODIC_CHECK_INTERVAL_MS,
  countActiveTransfers,
  isSafeForAutoInstall,
  shouldCheckOnResume,
} from './lib/updates.js';
import { createWakeController, mayWake, setDefaultWakeController } from './lib/wake.js';
import { ActionsView, FilesDock, FilesView, FilesViewer, loadOtherViews, ManageScreen, SettingsView } from './lazy.js';
import { createLink } from './link/index.js';
import { ActivityView } from './views/activity.js';
import { CutOff, CutOffContext, Notice, Sheet, useAskAgain, WakeSheet } from './views/common.js';
import { FileNameSingle } from './views/file-name.js';
import { sayLate, useSending } from './views/kept.js';
import { commandAccess, CommandComposer, hasCommandLine, mayCommand } from './views/command.js';
import { MachineTabs, openTab } from './views/machine.js';
import { goUp, leaveEntry, pushOver, watchDialogHistory } from './lib/history.js';
import { MachinesView } from './views/machines.js';
import { leaveOverlay } from './views/menu.js';
import { MiniPlayer } from './views/music-mini.js';
import { onOpenPower, pendingSentence, PowerButton, PowerMenu, powerRequest } from './views/power.js';
import { ScrollContainer } from './views/scroll-container.js';
import { ShareFlow } from './views/share.js';
import { StartView } from './views/start.js';

function createSessionCache() {
  try {
    return createCache(window.sessionStorage);
  } catch {
    return createCache(null);
  }
}

function createPersistentCache() {
  try {
    return createCache(window.localStorage);
  } catch {
    return createCache(null);
  }
}

function safeLocalStorage() {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function safeSessionStorage() {
  try {
    return window.sessionStorage;
  } catch {
    return null;
  }
}

const WAKE_TTL_MS = 120_000;
const ASK_BEFORE_DRAWING_MS = 30;
const ONLINE_AGAIN_MS = 60_000;
const NO_TOOLS = [];
const PASSIVE_REFRESH_TOOLS = new Set([
  'fleet.list',
  'fleet.ping',
  'sys.info',
  'sys.procs',
  'power.status',
  'job.list',
  'meta.whoami',
  'meta.version',
  'fs.list',
  'fs.stat',
  'fs.read',
  'fs.search',
  'fs.tags',
  'fs.thumb',
  'fav.list',
  'sync.list',
]);

/** Once a machine takes long it can be closed, and what came of it is said then. */
function ConfirmSheet({ request, technical, onClose, onLeft }) {
  // What the request says at first, until it looked at how things are now.
  const [seen, setSeen] = useState(null);
  const isSeen = seen?.request === request;
  const { summary, jobs } = isSeen ? seen : request;
  useEffect(() => {
    request.look?.().then((now) => setSeen({ request, ...now }));
  }, [request]);
  const [dryResult, setDryResult] = useState(null);
  const [dryError, setDryError] = useState(null);
  const [isDry, setDry] = useState(false);
  const { busy: isReal, slow, error: realError, isOpen, send } = useSending();
  const busy = isDry || isReal;
  const isRunning = useRef(false);
  isRunning.current = isReal;
  useEffect(() => () => {
    if (isRunning.current) onLeft();
  }, []);

  const resultRef = useRef(null);
  useLayoutEffect(() => {
    // The dry-run trigger disappears. Keep focus on the result, away from Confirm.
    if (dryResult && document.activeElement === document.body) resultRef.current?.focus();
  }, [dryResult]);

  async function runDry() {
    if (!request.onDryRun) return;
    setDry(true);
    setDryError(null);
    try {
      const res = await request.onDryRun();
      setDryResult(res);
    } catch (err) {
      setDryError(err);
    } finally {
      setDry(false);
    }
  }

  const refusalRef = useRef(null);
  const [forceReady, setForceReady] = useState(false);
  useLayoutEffect(() => {
    if (!realError) return undefined;
    // The button under the finger now forces. A double tap or a held Enter must not reach it.
    refusalRef.current?.focus();
    setForceReady(false);
    const timer = window.setTimeout(() => setForceReady(true), 800);
    return () => window.clearTimeout(timer);
  }, [realError]);

  async function runReal(run) {
    const done = await send(request.doing, run);
    // Closed while it ran: another sheet may be open by now.
    if (done && isOpen()) onClose(typeof done.result === 'function' ? done.result : null);
  }

  const commands = Array.isArray(dryResult?.commands)
    ? dryResult.commands.map((argv) => (Array.isArray(argv) ? argv.join(' ') : String(argv)))
    : Array.isArray(dryResult?.would_send)
      ? dryResult.would_send.map((addr) => `WoL packet -> ${addr}`)
      : [];
  // A busy machine refuses. The person has seen why, so the same button now offers to go ahead.
  // It cannot where a program on the machine asked not to be interrupted.
  const force =
    realError?.code === 'busy' && !realError.details?.inhibitors && request.onForce ? request.onForce : null;

  return html`
    <${Sheet} title=${request.title} onClose=${onClose} entry=${false}>
      <p class=${request.look && !isSeen ? 'late' : undefined} role=${request.look ? 'status' : undefined}>${summary}</p>
      ${jobs?.length > 0
        ? html`
            <div class="list">
              ${jobs.map(
                (j) => html`
                  <div class="row" key=${`${j.machine}:${j.id}`}>
                    <span class="body">
                      <${FileNameSingle} className=${technical ? 'title mono fn-title' : 'title fn-title'} lines=${technical ? 1 : 2}
                        name=${technical ? j.command || j.name || j.id : friendlyJobName(j)} />
                      <span class="sub">
                        ${j.created ? `Started ${formatRelativeTime(j.created)}` : 'Running'}
                      </span>
                    </span>
                  </div>
                `,
              )}
            </div>
          `
        : null}

      ${dryError ? html`<${Notice} error=${dryError} technical=${technical} />` : null}
      ${realError
        ? html`<div ref=${refusalRef} tabIndex="-1"><${Notice} error=${realError} technical=${technical} /></div>`
        : null}

      ${dryResult
        ? html`
            <div class="spaced" ref=${resultRef} tabIndex="-1">
              ${dryResult.would_refuse && dryResult.would_refuse.message !== realError?.message
                ? html`
                    <div class="notice neutral">
                      <strong>It would refuse right now</strong>
                      <span>${dryResult.would_refuse.message || String(dryResult.would_refuse)}</span>
                      ${dryResult.would_refuse.hint
                        ? html`<span class="hint">${dryResult.would_refuse.hint}</span>`
                        : null}
                    </div>
                  `
                : null}
              ${commands.length > 0
                ? html`
                    <h3 class="label">Dry run commands</h3>
                    <pre class="out wrap">${commands.join('\n')}</pre>
                  `
                : !dryResult.would_refuse
                  ? html`<pre class="out wrap">${JSON.stringify(dryResult, null, 2)}</pre>`
                  : null}
            </div>
          `
        : null}

      <div class="actions">
        <button type="button" class="btn" disabled=${isReal && !slow} onClick=${onClose}>${slow ? 'Close' : 'Cancel'}</button>
        ${technical && request.canDryRun && !dryResult
          ? html`
              <button type="button" class="btn" disabled=${busy}
                aria-busy=${isDry ? 'true' : undefined} onClick=${runDry}>
                Dry run
              </button>
            `
          : null}
        <button
          type="button"
          class=${request.danger === false ? 'btn primary full' : 'btn danger full'}
          disabled=${busy || (force && !forceReady)}
          aria-busy=${isReal ? 'true' : undefined}
          onClick=${() => runReal(force || request.onConfirm)}
        >
          <span>${force ? request.forceLabel : request.confirmLabel || 'Confirm'}</span>
        </button>
      </div>
    <//>
  `;
}

function App() {
  const rawLink = useMemo(() => createLink(), []);
  const activeCallsRef = useRef(0);
  const link = useMemo(() => {
    if (typeof rawLink.call !== 'function') return rawLink;
    const limited = withLimits(rawLink);
    return {
      ...limited,
      async call(tool, args, options) {
        const isInteractive = Boolean(options?.onEvent) || !PASSIVE_REFRESH_TOOLS.has(tool);
        if (isInteractive) activeCallsRef.current += 1;
        try {
          return await limited.call(tool, args, options);
        } finally {
          if (isInteractive) activeCallsRef.current = Math.max(0, activeCallsRef.current - 1);
        }
      },
    };
  }, [rawLink]);
  const sessionCache = useMemo(() => createSessionCache(), []);
  const persistentCache = useMemo(() => createPersistentCache(), []);
  const thumbCache = useMemo(() => createThumbCache(), []);
  const capsStore = useMemo(() => createCapabilitiesStore(link), [link]);
  const folderChanges = useMemo(() => createFolderChangesStore(), []);
  const musicController = useMemo(
    () => createMusicController({ link, capsStore, thumbCache }),
    [link, capsStore, thumbCache],
  );
  const [musicState, setMusicState] = useState(() => musicController.getState());
  const [musicOverlayOpen, setMusicOverlayOpen] = useState(false);
  const [musicTransitionFromRect, setMusicTransitionFromRect] = useState(null);
  const musicOverlayHistoryRef = useRef(false);
  const prevMusicTrackRef = useRef({ machine: null, path: null });
  useEffect(() => {
    setMusicState(musicController.getState());
    return musicController.subscribe(setMusicState);
  }, [musicController]);
  useEffect(() => () => musicController.dispose(), [musicController]);
  useEffect(() => () => capsStore.dispose(), [capsStore]);
  useEffect(() => () => folderChanges.dispose(), [folderChanges]);

  // Reset any leftover native immersive or screen-on state once on page boot / reload.
  useEffect(() => {
    Promise.resolve(link?.immersive?.(false)).catch(() => {});
    Promise.resolve(link?.keepScreenOn?.(false)).catch(() => {});
  }, [link]);
  const shellRef = useRef(null);
  const mainRef = useRef(null);
  const refreshAbortRef = useRef(null);
  const refreshInFlightRef = useRef(false);
  const onlineAtRef = useRef(0);
  const resumingRef = useRef(false);
  const screenRefreshRef = useRef(null);
  const popStateInterceptorRef = useRef(null);
  const swipeRef = useRef(null);
  const touchSwipeRef = useRef(null);
  const filesHistoryDepthRef = useRef(0);
  const viewerHistoryPushedRef = useRef(false);
  const pendingReplaceAfterPopRef = useRef(null);
  const closingOverlay = useRef(false);
  function popOverlay() {
    closingOverlay.current = true;
    leaveEntry();
  }
  /** Runs `go` once the entry of an overlay that just closed is gone. */
  function afterOverlay(go) {
    if (closingOverlay.current) window.addEventListener('popstate', () => window.setTimeout(go), { once: true });
    else go();
  }
  const filesSheetHistoryRef = useRef(false);
  const filesSelectHistoryRef = useRef(false);
  const lastHashRef = useRef(window.location.hash);
  const filesBulkHandlersRef = useRef({});
  const toastTimerRef = useRef(null);
  const toastSeqRef = useRef(0);
  const toastRef = useRef(null);
  // Messages about work that still runs. They come back after any other one.
  const lastingToastsRef = useRef([]);
  const deviceTransfersRef = useRef([]);
  const prevTransferStatesRef = useRef(null);
  const activeTransferJobsRef = useRef(new Map());
  const seenTransferJobsRef = useRef(new Map());
  const [activeTransferJobCount, setActiveTransferJobCount] = useState(0);
  // Bumped each time this interface starts a background transfer job, so an open Activity list
  // loads again and picks up a job that registered after its own last load.
  const [transferStartSeq, setTransferStartSeq] = useState(0);

  const [settings, setSettings] = useState(() => {
    const loaded = readSettings(safeLocalStorage());
    if (link.mockFlags?.has('tech')) {
      return { ...loaded, technical: true };
    }
    return loaded;
  });
  const [viewportWidth, setViewportWidth] = useState(() => window.innerWidth);
  const wide = useWide(viewportWidth);
  const [route, setRoute] = useState(() => parseRoute(window.location.hash));
  const [booting, setBooting] = useState(true);
  const [linkState, setLinkState] = useState(null);
  const [tools, setTools] = useState(NO_TOOLS);
  // Until the link answers, the Machines screen shows the machines this device knew last.
  const [remembered] = useState(() =>
    typeof link.initialFleetCache === 'function' || extractHashToken(window.location.hash).token
      ? null
      : hydrateFleetCache(persistentCache.get('fleet')?.value),
  );
  const [showRemembered, setShowRemembered] = useState(false);
  const [answered, setSnapshot] = useState(null);
  const snapshot = !booting ? answered : showRemembered ? remembered : null;
  const [fleetError, setFleetError] = useState(null);
  const [refreshing, setRefreshing] = useState(false);
  const [confirmRequest, setConfirmRequest] = useState(null);
  const [jumpOpen, setJumpOpen] = useState(false);
  // The machine whose power menu is open.
  const [powerFor, setPowerFor] = useState(null);
  // The machine whose power menu opens once it has answered, and has its button.
  const [powerWanted, setPowerWanted] = useState(null);
  const [commandRunsByMachine, setCommandRunsByMachine] = useState({});
  // What is typed on a machine's command line stays with that machine.
  const [commandDrafts, setCommandDrafts] = useState({});
  const [pairingOpen, setPairingOpen] = useState(false);
  const [pairNotice, setPairNotice] = useState(null);
  const [updateState, setUpdateState] = useState(null);
  const [whatIsNewOpen, setWhatIsNewOpen] = useState(false);
  const [startupUpdating, setStartupUpdating] = useState(false);
  const [wakeSentAt, setWakeSentAt] = useState({});
  const [wakeUiState, setWakeUiState] = useState({ sheet: null, wakingMachines: new Set() });
  const [toast, setToast] = useState(null);
  const [deviceTransfers, setDeviceTransfers] = useState([]);
  const [filesSortPref, setFilesSortPref] = useState(() => readSortPreference(safeLocalStorage()));
  const [filesKindFilter, setFilesKindFilter] = useState('');
  const [filesShowHidden, setFilesShowHidden] = useState(false);
  const [filesSelecting, setFilesSelecting] = useState(false);
  const [filesSelectedPaths, setFilesSelectedPaths] = useState(() => new Set());
  const [filesSheet, setFilesSheet] = useState(null);
  const [filesViewModeOverride, setFilesViewModeOverride] = useState(null);
  const [filesResolvedViewMode, setFilesResolvedViewMode] = useState('list');
  const [filesMeta, setFilesMeta] = useState({ caps: null, resolvedPath: null, entries: [], syncFolders: [] });
  const [filesSearchSummary, setFilesSearchSummary] = useState({ count: 0, machineCount: 0 });
  const sheetHistoryRef = useRef(false);
  const learnInFlightRef = useRef(false);
  const updateCheckInFlightRef = useRef(false);
  const userInteractedRef = useRef(false);
  const firstScreenShownRef = useRef(false);
  const startupAutoInstallRanRef = useRef(false);
  const updateStateRef = useRef(updateState);
  updateStateRef.current = updateState;
  const confirmRequestRef = useRef(confirmRequest);
  confirmRequestRef.current = confirmRequest;
  const whatIsNewOpenRef = useRef(whatIsNewOpen);
  whatIsNewOpenRef.current = whatIsNewOpen;
  const commandDraftsRef = useRef(commandDrafts);
  commandDraftsRef.current = commandDrafts;
  const anyDraft = (test) => Object.values(commandDraftsRef.current).some(test);
  const pairingOpenRef = useRef(pairingOpen);
  pairingOpenRef.current = pairingOpen;
  const filesSheetRef = useRef(filesSheet);
  filesSheetRef.current = filesSheet;
  const filesSelectedPathsRef = useRef(filesSelectedPaths);
  filesSelectedPathsRef.current = filesSelectedPaths;
  const wakeSheetOpenRef = useRef(false);
  // Work that waits for a machine is lost in a restart.
  wakeSheetOpenRef.current = Boolean(wakeUiState?.sheet || wakeUiState?.hasWork);
  const activeTransfersCountRef = useRef(0);
  activeTransfersCountRef.current = countActiveTransfers(deviceTransfers);

  const nodeInfo = linkState?.nodes?.[0] || null;
  const nodeInfoRef = useRef(nodeInfo);
  nodeInfoRef.current = nodeInfo;
  // What stands beside the list of a wide window until a machine is opened.
  const shownRef = useRef(null);
  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;
  const wideRef = useRef(wide);
  wideRef.current = wide;
  const settingsRef = useRef(settings);
  settingsRef.current = settings;

  const allowedSet = useMemo(
    () => (nodeInfo?.whoami?.tools ? new Set(nodeInfo.whoami.tools) : null),
    [nodeInfo],
  );
  const allowedSetRef = useRef(allowedSet);
  allowedSetRef.current = allowedSet;
  // What this device may do differs between machines.
  const [capsRev, setCapsRev] = useState(0);
  useEffect(() => capsStore.subscribe(() => setCapsRev((n) => n + 1)), [capsStore]);
  const allowedOnMachine = useCallback(
    (name) => allowedOn({ capsStore, nodeInfo, allowedSet }, name),
    [capsStore, capsRev, nodeInfo, allowedSet],
  );
  const wakeControllerRef = useRef(null);

  const deviceNoun = useMemo(
    () => link.deviceNoun
      || detectDeviceNoun(link.kind, typeof navigator !== 'undefined' ? navigator.userAgent : '', viewportWidth),
    [link, viewportWidth],
  );

  const updateSettings = useCallback((patch) => {
    setSettings((prev) => {
      const next = writeSettings(safeLocalStorage(), { ...prev, ...patch });
      applySettingsToRoot(document.documentElement, next);
      return next;
    });
  }, []);

  useEffect(() => {
    applySettingsToRoot(document.documentElement, settings);
    if (document.documentElement?.dataset) {
      document.documentElement.dataset.deviceNoun = deviceNoun;
    }
  }, [settings, deviceNoun]);

  const routeRef = useRef(route);
  routeRef.current = route;
  toastRef.current = toast;
  deviceTransfersRef.current = deviceTransfers;

  const isTerminalTransferState = (state) => state === 'done' || state === 'failed' || state === 'cancelled';

  const allTrackedTransfersTerminal = (ids, list) => {
    if (!Array.isArray(ids) || ids.length === 0) return false;
    const byId = new Map((list || []).map((t) => [t.id, t.state]));
    return ids.every((id) => isTerminalTransferState(byId.get(id)));
  };

  const formatTransferFailureToast = (failedList) => {
    if (!Array.isArray(failedList) || failedList.length === 0) return '';
    if (failedList.length === 1) {
      const item = failedList[0];
      const verb = item.direction === 'upload' ? 'Upload' : 'Download';
      const name = item.name || 'file';
      const errObj =
        item.error && typeof item.error === 'object'
          ? { ...item.error, machine: item.error.machine || item.machine || null }
          : item.error;
      const detailText = errObj
        ? plainErrorMessage(errObj, '', { technical: Boolean(settingsRef.current?.technical), deviceNoun })
        : '';
      const detail = detailText ? ` ${detailText}` : '';
      if (item.unsure || isAnswerLost(item.error)) return `${name} may not have been ${verb.toLowerCase()}ed.${detail}`;
      return `${verb} of ${name} failed.${detail}`;
    }
    return `${failedList.length} transfers failed.`;
  };

  function startToastTimer() {
    clearTimeout(toastTimerRef.current);
    const { ttlMs, tone } = toastRef.current || {};
    // What went wrong while nobody could see it stays until the window was in sight long enough to read it.
    const waits = tone === 'error' && !isForegroundVisible(link);
    toastTimerRef.current = ttlMs && !waits ? window.setTimeout(clearToast, ttlMs) : null;
  }
  function presentToast(next) {
    toastRef.current = next;
    setToast(next);
    startToastTimer();
  }
  const clearToast = useCallback(() => {
    lastingToastsRef.current = lastingToastsRef.current.filter((t) => t !== toastRef.current);
    presentToast(lastingToastsRef.current.find((t) => t.late) || lastingToastsRef.current.at(-1) || null);
  }, []);

  useEffect(() => {
    const unsubscribe = subscribeForegroundVisibility(link, () => toastRef.current?.tone === 'error' && startToastTimer());
    return () => {
      unsubscribe();
      clearTimeout(toastTimerRef.current);
    };
  }, [link]);

  const registerScreenRefresh = useCallback((fn) => {
    if (typeof fn !== 'function') return () => {};
    screenRefreshRef.current = fn;
    return () => {
      if (screenRefreshRef.current === fn) {
        screenRefreshRef.current = null;
      }
    };
  }, []);

  const observeTransferJobs = useCallback(
    (jobs) => {
      folderChanges.observeTransferJobs(jobs, seenTransferJobsRef.current);
    },
    [folderChanges],
  );

  const trackTransferJobs = useCallback((jobs, toastSeq = null) => {
    const clean = Array.isArray(jobs) ? jobs.filter((j) => j && j.id) : [];
    if (clean.length === 0) return;
    let added = false;
    let started = false;
    // What one toast spoke of, to say once all of it has arrived.
    const batch = toastSeq === null ? null : { jobs: clean, arrived: 0 };
    for (const job of clean) {
      const key = `${job.machine || ''}:${job.id}`;
      if (!activeTransferJobsRef.current.has(key)) started = true;
      activeTransferJobsRef.current.set(key, {
        ...job,
        toastSeq,
        batch,
        startedAt: Date.now(),
      });
      if (!seenTransferJobsRef.current.has(key)) {
        seenTransferJobsRef.current.set(key, { state: 'running', filesDone: 0 });
      }
      added = true;
    }
    if (added) {
      setActiveTransferJobCount(activeTransferJobsRef.current.size);
    }
    if (started) {
      setTransferStartSeq((n) => n + 1);
    }
  }, []);

  const showToast = useCallback(
    (message, opts = {}) => {
      if (!message) return;
      const actionHref = opts.actionHref || null;
      const suppressOnActivity =
        opts.suppressOnActivity !== undefined
          ? Boolean(opts.suppressOnActivity)
          : actionHref === '#/activity';
      const transferJobs = Array.isArray(opts.transferJobs)
        ? opts.transferJobs.filter((j) => j && j.id)
        : [];
      const seq = ++toastSeqRef.current;

      // Always track background transfer jobs for live folder refresh, even if the toast
      // is suppressed on Activity or later dismissed.
      if (transferJobs.length > 0) {
        trackTransferJobs(transferJobs, seq);
      }
      if (opts.transferJobsPromise && typeof opts.transferJobsPromise.then === 'function') {
        opts.transferJobsPromise
          .then((jobs) => {
            const clean = Array.isArray(jobs) ? jobs.filter((j) => j && j.id) : [];
            if (clean.length === 0) return;
            trackTransferJobs(clean, seq);
            if (toastRef.current?.seq !== seq) return;
            const updated = { ...toastRef.current, transferJobs: clean };
            toastRef.current = updated;
            setToast(updated);
          })
          .catch(() => {});
      }

      if (suppressOnActivity && routeRef.current?.section === 'activity') {
        return;
      }
      const transferIds = Array.isArray(opts.transferIds) ? opts.transferIds.filter(Boolean) : [];
      if (transferIds.length > 0 && allTrackedTransfersTerminal(transferIds, deviceTransfersRef.current)) {
        return;
      }
      const tracksTransfer =
        transferIds.length > 0 ||
        transferJobs.length > 0 ||
        Boolean(opts.transferIdsPromise) ||
        Boolean(opts.transferJobsPromise);
      const nextToast = {
        seq,
        message,
        summary: opts.summary,
        actionLabel: opts.actionLabel || null,
        actionHref,
        onAction: typeof opts.onAction === 'function' ? opts.onAction : null,
        tone: opts.tone || null,
        suppressOnActivity,
        transferIds,
        transferJobs,
        late: Boolean(opts.late),
        ttlMs: opts.until
          ? null
          : typeof opts.ttlMs === 'number'
            ? opts.ttlMs
            : tracksTransfer || typeof opts.onAction === 'function'
              ? 8000
              : opts.tone === 'error'
                ? 6000
                : 4500,
      };
      if (opts.until || opts.late) lastingToastsRef.current.push(nextToast);
      opts.until?.finally(() => {
        if (toastRef.current === nextToast) clearToast();
        else lastingToastsRef.current = lastingToastsRef.current.filter((t) => t !== nextToast);
      });
      // What failed unseen is read first, one after the other. Only what answers a press comes in
      // between, and what goes on waits until the rest was read.
      if (opts.until ? toastRef.current?.ttlMs : opts.late && toastRef.current?.late) return;
      presentToast(nextToast);

      if (opts.transferIdsPromise && typeof opts.transferIdsPromise.then === 'function') {
        opts.transferIdsPromise
          .then((ids) => {
            const clean = Array.isArray(ids) ? ids.filter(Boolean) : [];
            if (clean.length === 0 || toastRef.current?.seq !== seq) return;
            if (allTrackedTransfersTerminal(clean, deviceTransfersRef.current)) {
              clearToast();
              return;
            }
            const updated = { ...toastRef.current, transferIds: clean };
            toastRef.current = updated;
            setToast(updated);
          })
          .catch(() => {});
      }
    },
    [clearToast, trackTransferJobs],
  );

  useEffect(() => {
    if (
      route.section === 'activity' &&
      (toastRef.current?.suppressOnActivity || toastRef.current?.actionHref === '#/activity')
    ) {
      clearToast();
    }
  }, [route.section, clearToast]);

  // Keep device transfer queue in sync when the link supports it.
  useEffect(() => {
    prevTransferStatesRef.current = null;
    if (!linkState?.ready || typeof link.transfers !== 'function') {
      deviceTransfersRef.current = [];
      setDeviceTransfers([]);
      return undefined;
    }
    const applyTransfers = (list) => {
      const prevStates = prevTransferStatesRef.current;
      const nextStates = new Map(list.map((t) => [t.id, t.state]));
      const newlyFailed = [];
      if (prevStates !== null) {
        for (const item of list) {
          const prev = prevStates.get(item.id);
          if (item.state === 'failed' && prev !== 'failed') {
            newlyFailed.push(item);
          }
        }
        folderChanges.observeDeviceTransfers(list, prevStates);
      }
      prevTransferStatesRef.current = nextStates;
      deviceTransfersRef.current = list;
      setDeviceTransfers(list);

      const currentToast = toastRef.current;
      if (
        currentToast?.transferIds?.length > 0 &&
        allTrackedTransfersTerminal(currentToast.transferIds, list)
      ) {
        clearToast();
      }

      if (newlyFailed.length > 0) {
        const onActivity = routeRef.current?.section === 'activity';
        showToast(formatTransferFailureToast(newlyFailed), {
          tone: 'error',
          suppressOnActivity: false,
          ...(onActivity ? {} : { actionLabel: 'Activity', actionHref: '#/activity' }),
        });
      }
    };
    return followTransfers(link, applyTransfers).stop;
  }, [link, linkState?.ready, clearToast, showToast, folderChanges]);

  // Track background fs.transfer jobs until they finish — even minutes after the toast closes —
  // so destination (and source, on move) folders refresh live as files arrive and when done.
  useEffect(() => {
    if (activeTransferJobCount <= 0 || !linkState?.ready) {
      return undefined;
    }
    let alive = true;
    let timer = null;
    const isTerminalJob = (s) => ['succeeded', 'failed', 'cancelled', 'interrupted', 'unknown'].includes(s);

    const checkJobs = async () => {
      if (!alive) return;
      const entries = Array.from(activeTransferJobsRef.current.entries());
      if (entries.length === 0) {
        setActiveTransferJobCount(0);
        return;
      }

      // One that is off is asked again when it is back.
      const isOff = (name) => snapshotRef.current?.machines?.find((m) => m.name === name)?.reachable === false;
      const statuses = await Promise.all(
        entries.filter(([, job]) => !isOff(job.machine)).map(([key, job]) =>
          callWithTimeout(link, 'job.status', { id: job.id }, { on: job.machine || nodeInfoRef.current?.node })
            .then((st) => ({ key, job, status: st }))
            // Asking again would not change that answer.
            .catch((err) => ({ key, job, status: ['not_found', 'denied'].includes(err?.code) ? { state: 'unknown' } : null })),
        ),
      );
      if (!alive) return;

      const failed = [];
      let arrived = null;
      const completedToastSeqs = new Set();

      for (const { key, job, status } of statuses) {
        if (!status) continue;
        const normalized = {
          ...status,
          kind: status.kind || 'transfer',
          machine: job.machine || status.machine || nodeInfoRef.current?.node,
          move: status.move ?? job.move,
          destMachine: job.destMachine,
          srcMachine: job.srcMachine,
        };
        const prevSeen = seenTransferJobsRef.current.get(key);
        folderChanges.observeTransferJobs([normalized], seenTransferJobsRef.current);

        // Fallback if a minimal node's job.status omits `to` / `from`: use our tracked destination.
        const justFinished = status.state === 'succeeded' && prevSeen?.state !== 'succeeded';
        if (justFinished && !status.to && job.destMachine && job.destDir) {
          folderChanges.changed(job.destMachine, job.destDir, { throttle: false, reason: 'transfer' });
          if (job.move && job.srcMachine && job.srcDir) {
            folderChanges.changed(job.srcMachine, job.srcDir, { throttle: false, reason: 'transfer' });
          }
        } else if (
          !justFinished &&
          !status.to &&
          (status.state === 'running' || status.state === 'starting') &&
          (status.progress?.files_done || 0) > (prevSeen?.filesDone || 0) &&
          job.destMachine &&
          job.destDir
        ) {
          folderChanges.changed(job.destMachine, job.destDir, {
            throttle: true,
            reason: 'transfer-progress',
          });
        }

        if (isTerminalJob(status.state)) {
          activeTransferJobsRef.current.delete(key);
          if (job.toastSeq != null) completedToastSeqs.add(job.toastSeq);
          if (status.state === 'succeeded' && job.batch && ++job.batch.arrived === job.batch.jobs.length) arrived = job.batch.jobs;
          if (!['succeeded', 'cancelled'].includes(status.state)) failed.push({ ...job, state: status.state });
        }
      }

      if (activeTransferJobsRef.current.size !== entries.length) {
        setActiveTransferJobCount(activeTransferJobsRef.current.size);
      }

      const curToast = toastRef.current;
      if (curToast && completedToastSeqs.has(curToast.seq)) {
        const stillForToast = Array.from(activeTransferJobsRef.current.values()).some(
          (j) => j.toastSeq === curToast.seq,
        );
        if (!stillForToast) clearToast();
      }

      if (failed.length > 0) {
        const onActivity = routeRef.current?.section === 'activity';
        const first = failed[0];
        const msg =
          failed.length === 1
            ? first.state === 'unknown'
              ? `${first.label || 'It'} may not have been ${first.move ? 'moved' : 'copied'} to ${first.destMachine || 'the other machine'}.`
              : `${first.move ? 'Move' : 'Copy'} of ${first.label || 'item'} to ${first.destMachine || 'machine'} failed.`
            : `${failed.length} transfers failed.`;
        showToast(msg, {
          tone: 'error',
          suppressOnActivity: false,
          ...(onActivity ? {} : { actionLabel: 'Activity', actionHref: '#/activity' }),
        });
      } else if (arrived && !toastRef.current?.actionLabel && toastRef.current?.tone !== 'error') {
        const [{ move, label, destMachine }] = arrived;
        const what = arrived.length > 1 ? `${arrived.length} items` : label || '1 item';
        showToast(`${move ? 'Moved' : 'Copied'} ${what} to ${destMachine}`, { suppressOnActivity: true });
      }

      if (activeTransferJobsRef.current.size > 0 && alive) {
        const oldest = Math.min(
          ...Array.from(activeTransferJobsRef.current.values()).map((j) => j.startedAt || Date.now()),
        );
        const isAnswered = statuses.some(({ status }) => status);
        const delayMs = !isAnswered ? 5000 : Date.now() - oldest > 15_000 ? 1500 : 700;
        timer = window.setTimeout(checkJobs, delayMs);
      }
    };

    timer = window.setTimeout(checkJobs, 700);
    return () => {
      alive = false;
      if (timer) window.clearTimeout(timer);
    };
  }, [activeTransferJobCount, link, linkState?.ready, clearToast, showToast, folderChanges]);

  // Also observe transfer jobs discovered through fleet refreshes.
  useEffect(() => {
    if (!snapshot?.machines) return;
    const allJobs = [];
    for (const m of snapshot.machines) {
      if (!m?.name || !Array.isArray(m.jobs)) continue;
      for (const j of m.jobs) {
        if (j && j.kind === 'transfer') {
          allJobs.push({ ...j, machine: m.name });
        }
      }
    }
    if (allJobs.length > 0) {
      folderChanges.observeTransferJobs(allJobs, seenTransferJobsRef.current);
    }
  }, [snapshot, folderChanges]);

  useEffect(() => {
    const el = shellRef.current?.parentElement;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver((entries) => {
      for (const entry of entries) {
        setViewportWidth(entry.contentRect.width);
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  useEffect(() => guardPresses(), []);
  // A phone's keyboard lies over the page: what is typed in scrolls to where it shows.
  useEffect(() => {
    function onInsets() {
      if (!document.documentElement.hasAttribute('data-keyboard')) return;
      const field = document.activeElement;
      if (field?.matches('input, textarea')) field.scrollIntoView({ block: 'nearest' });
    }
    window.addEventListener('legion-insets', onInsets);
    return () => window.removeEventListener('legion-insets', onInsets);
  }, []);
  // A folder and an open file place the focus themselves, by the name of the file.
  useEffect(() => {
    const isPlaced = () => {
      const files = filesRouteOf(routeRef.current);
      return Boolean(files?.viewer || files?.view === 'folder');
    };
    return keepFocus(shellRef.current, isPlaced);
  }, []);

  useEffect(() => {
    function syncRoute() {
      // A late hashchange for the underlying tab can follow opening Jump to.
      // Only a change away from its own history entry should dismiss it.
      if (!window.history.state?.legionJump) setJumpOpen(false);
      lastHashRef.current = window.location.hash;
      const prevRoute = routeRef.current;
      if (wakeControllerRef.current) {
        wakeControllerRef.current.leaveScreen();
      }
      const next = parseRoute(window.location.hash);
      if (next.section !== 'files') {
        filesHistoryDepthRef.current = 0;
        viewerHistoryPushedRef.current = false;
      } else if (!next.viewer) {
        viewerHistoryPushedRef.current = false;
      } else if (window.history.state?.legionViewerOverlay) {
        viewerHistoryPushedRef.current = true;
      }
      if (filesSelectHistoryRef.current && !window.history.state?.legionFilesSelect) {
        filesSelectHistoryRef.current = false;
        setFilesSelecting(false);
        setFilesSelectedPaths(new Set());
      }
      if (
        (prevRoute?.section === 'files' && (next.section !== 'files' || next.machine !== prevRoute.machine || next.path !== prevRoute.path)) ||
        (prevRoute?.section === 'machines' && (next.section !== 'machines' || next.machine !== prevRoute.machine || next.tab !== prevRoute.tab))
      ) {
        setFilesViewModeOverride(null);
        setFilesKindFilter('');
      }
      // One change of the address can arrive twice. Only leaving the machine closes its menu.
      setPowerFor((open) => (open === next.machine ? open : null));
      setPowerWanted((wanted) => (wanted === next.machine && next.tab === 'overview' ? wanted : null));
      setRoute(next);
    }
    function onPopState() {
      closingOverlay.current = false;
      if (pendingReplaceAfterPopRef.current) {
        const nextHref = pendingReplaceAfterPopRef.current;
        pendingReplaceAfterPopRef.current = null;
        window.history.replaceState(null, '', nextHref);
        syncRoute();
        return;
      }
      const st = window.history.state;
      setJumpOpen(Boolean(st?.legionJump));
      if (st?.legionJump) return;
      if (sheetHistoryRef.current && !st?.legionSheet) {
        sheetHistoryRef.current = false;
        setConfirmRequest(null);
        return;
      }
      if (musicOverlayHistoryRef.current && !st?.legionMusicOverlay) {
        musicOverlayHistoryRef.current = false;
        setMusicOverlayOpen(false);
        return;
      }
      if (filesSheetHistoryRef.current && !st?.legionFilesSheet) {
        filesSheetHistoryRef.current = false;
        setFilesSheet(null);
        return;
      }
      if (filesSelectHistoryRef.current && !st?.legionFilesSelect) {
        filesSelectHistoryRef.current = false;
        setFilesSelecting(false);
        setFilesSelectedPaths(new Set());
        return;
      }
      if (popStateInterceptorRef.current?.()) {
        lastHashRef.current = window.location.hash;
        return;
      }
      if (window.location.hash !== lastHashRef.current) {
        if (filesHistoryDepthRef.current > 0) {
          filesHistoryDepthRef.current -= 1;
        }
        syncRoute();
      }
    }
    watchDialogHistory();
    window.addEventListener('hashchange', syncRoute);
    window.addEventListener('popstate', onPopState);
    // A link followed while this was starting.
    if (window.location.hash !== lastHashRef.current) syncRoute();
    return () => {
      window.removeEventListener('hashchange', syncRoute);
      window.removeEventListener('popstate', onPopState);
    };
  }, []);

  useEffect(() => {
    const onOpenPairing = () => {
      if (link.kind === 'app') setPairingOpen(true);
    };
    window.addEventListener('legion:open-pairing', onOpenPairing);
    return () => window.removeEventListener('legion:open-pairing', onOpenPairing);
  }, [link]);

  const mergeBackendState = useCallback((updated) => {
    if (!updated || !Array.isArray(updated.nodes)) return;
    setLinkState((prev) => {
      if (!prev) return updated;
      const prevByNode = new Map((prev.nodes || []).map((n) => [n.node, n]));
      const mergedNodes = updated.nodes.map((n) => {
        const old = prevByNode.get(n.node);
        if (!old) return n;
        return {
          ...n,
          version: n.version || old.version,
          build: n.build ?? old.build,
          protocol: n.protocol ?? old.protocol,
          whoami: n.whoami || old.whoami,
          reachable: n.reachable !== undefined ? n.reachable : old.reachable,
          whoamiStale: n.whoamiStale !== undefined ? n.whoamiStale : old.whoamiStale,
          roleCheckedAt: n.roleCheckedAt || n.role_checked_at || old.roleCheckedAt || old.role_checked_at || null,
          unreachableError: n.unreachableError !== undefined ? n.unreachableError : old.unreachableError,
        };
      });
      return {
        ...prev,
        ...updated,
        nodes: mergedNodes,
      };
    });
  }, []);

  const triggerLearnInBackground = useCallback(() => {
    if (typeof link.learn !== 'function' || learnInFlightRef.current) return;
    learnInFlightRef.current = true;
    link
      .learn()
      .then((res) => {
        if (res?.state) mergeBackendState(res.state);
      })
      .catch(() => {})
      .finally(() => {
        learnInFlightRef.current = false;
      });
  }, [link, mergeBackendState]);

  // Refresh link route and learn-rejection state whenever Settings -> Connections opens so
  // route changes caused by recent calls or streams (e.g. relay -> direct) appear immediately.
  useEffect(() => {
    if (link.kind !== 'app' || typeof link.state !== 'function') return;
    if (route.section !== 'settings' || route.page !== 'connections') return;
    let alive = true;
    link
      .state()
      .then((st) => {
        if (alive && st) mergeBackendState(st);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [link, route.section, route.page, mergeBackendState]);

  const checkUpdatesQuietly = useCallback(async () => {
    if (typeof link.checkUpdates !== 'function' || updateCheckInFlightRef.current) return;
    updateCheckInFlightRef.current = true;
    try {
      const next = await link.checkUpdates();
      if (next) setUpdateState(next);
    } catch {
      // A check that finds no machine reachable stays quiet.
    } finally {
      updateCheckInFlightRef.current = false;
    }
  }, [link]);

  const handleCheckUpdates = useCallback(async () => {
    if (typeof link.checkUpdates !== 'function') return null;
    updateCheckInFlightRef.current = true;
    try {
      const next = await link.checkUpdates();
      if (next) setUpdateState(next);
      return next;
    } finally {
      updateCheckInFlightRef.current = false;
    }
  }, [link]);

  const handleInstallUpdate = useCallback(async () => {
    if (typeof link.installUpdate !== 'function') return null;
    const promptConfirm = () => {
      if (!sheetHistoryRef.current) {
        pushOver({ legionSheet: true });
        sheetHistoryRef.current = true;
      }
      setConfirmRequest({
        title: 'Update and restart now?',
        doing: 'Installing the update',
        summary:
          'Something is still running in Legion. Installing the update will restart the app and interrupt it.',
        confirmLabel: 'Update now',
        danger: false,
        async onConfirm() {
          const next = await link.installUpdate({ confirmInterrupt: true });
          if (next) setUpdateState(next);
        },
      });
    };
    if (
      anyDraft((d) => d.running) ||
      activeCallsRef.current > 0 ||
      activeTransfersCountRef.current > 0 ||
      wakeControllerRef.current?.getState().hasWork ||
      resumingRef.current
    ) {
      promptConfirm();
      return null;
    }
    try {
      const next = await link.installUpdate();
      if (next) setUpdateState(next);
      return next;
    } catch (err) {
      if (err?.code === 'conflict') {
        promptConfirm();
        return null;
      }
      throw err;
    }
  }, [link]);

  const handleSetAutoUpdate = useCallback(
    async (enabled) => {
      if (typeof link.setAutoUpdate !== 'function') return null;
      const next = await link.setAutoUpdate(enabled);
      if (next) setUpdateState(next);
      return next;
    },
    [link],
  );

  const handleDismissUpdateNotice = useCallback(async () => {
    setWhatIsNewOpen(false);
    if (typeof link.dismissUpdateNotice !== 'function') return;
    try {
      const next = await link.dismissUpdateNotice();
      if (next) setUpdateState(next);
    } catch {
      // Ignore dismiss failure; next load will re-read state.
    }
  }, [link]);

  const applyLocalNodeMigration = useCallback(
    (realName) => {
      if (!isRealMachineName(realName)) return;
      migrateLocalMachineStorage(realName, {
        localStorage: safeLocalStorage(),
        sessionStorage: safeSessionStorage(),
      });
      capsStore.renameMachine(LOCAL_PIPE_CONNECTION, realName);
      capsStore.renameMachine(PENDING_LOCAL_MACHINE_NAME, realName);
      folderChanges.renameMachine(LOCAL_PIPE_CONNECTION, realName);
      folderChanges.renameMachine(PENDING_LOCAL_MACHINE_NAME, realName);
      thumbCache.renameMachine(LOCAL_PIPE_CONNECTION, realName);
      thumbCache.renameMachine(PENDING_LOCAL_MACHINE_NAME, realName);
      musicController.renameMachine(LOCAL_PIPE_CONNECTION, realName);
      musicController.renameMachine(PENDING_LOCAL_MACHINE_NAME, realName);

      const cur = routeRef.current;
      if (cur) {
        let changed = false;
        const nextRoute = { ...cur };
        if (isLocalConnectionName(cur.machine) || isPendingLocalName(cur.machine)) {
          nextRoute.machine = realName;
          changed = true;
        }
        if (
          cur.viewer &&
          (isLocalConnectionName(cur.viewer.machine) || isPendingLocalName(cur.viewer.machine))
        ) {
          nextRoute.viewer = { ...cur.viewer, machine: realName };
          changed = true;
        }
        if (
          cur.section === 'settings' &&
          cur.page === 'connections' &&
          cur.sub === 'node' &&
          (isLocalConnectionName(cur.item) || isPendingLocalName(cur.item))
        ) {
          nextRoute.item = realName;
          changed = true;
        }
        if (changed) {
          const nextHref = routeHref(nextRoute);
          if (nextHref && nextHref !== window.location.hash) {
            window.history.replaceState(window.history.state, '', nextHref);
            lastHashRef.current = nextHref;
          }
          setRoute(nextRoute);
        }
      }
    },
    [capsStore, folderChanges, thumbCache],
  );

  const handleLocalNodeResolved = useCallback(
    (realName) => {
      if (!isRealMachineName(realName)) return;
      if (typeof link.setLocalMachineName === 'function') {
        link.setLocalMachineName(realName);
      }
      applyLocalNodeMigration(realName);
      setLinkState((prev) => {
        if (!prev || !Array.isArray(prev.nodes)) return prev;
        const isSelfName = (name) =>
          name === realName || isLocalConnectionName(name) || isPendingLocalName(name);
        const mapLocalHop = (name) =>
          isLocalConnectionName(name) || isPendingLocalName(name) ? realName : name;
        const indexByName = new Map();
        const nextNodes = [];
        for (const n of prev.nodes) {
          if (!n) continue;
          const isLocalEntry =
            n.isLocalComputer ||
            n.nodeNamePending ||
            n.via === LOCAL_PIPE_CONNECTION ||
            isPendingLocalName(n.node);
          const nodeName = isLocalEntry ? realName : n.node;
          if (!nodeName) continue;
          const entry = isLocalEntry
            ? {
                ...n,
                node: realName,
                via: LOCAL_PIPE_CONNECTION,
                route: 'direct',
                route_via: null,
                learned_from: null,
                identity_changed: null,
                isLocalComputer: true,
                nodeNamePending: false,
                reachable: true,
                whoami: n.whoami ? { ...n.whoami, node: realName } : n.whoami,
              }
            : {
                ...n,
                route_via: mapLocalHop(n.route_via),
                learned_from: mapLocalHop(n.learned_from),
              };
          if (indexByName.has(nodeName)) {
            if (isLocalEntry) nextNodes[indexByName.get(nodeName)] = entry;
            continue;
          }
          indexByName.set(nodeName, nextNodes.length);
          nextNodes.push(entry);
        }
        let nextRoutes = prev.routes;
        if (prev.routes && typeof prev.routes === 'object') {
          const hadLocal = Object.keys(prev.routes).some((k) => isSelfName(k));
          const rebuilt = {};
          for (const [k, info] of Object.entries(prev.routes)) {
            if (!k || isSelfName(k)) continue;
            rebuilt[k] =
              info && typeof info === 'object'
                ? { ...info, via: mapLocalHop(info.via), introducer: mapLocalHop(info.introducer) }
                : info;
          }
          if (hadLocal) {
            rebuilt[realName] = { kind: 'direct', via: null, introducer: null };
          }
          nextRoutes = rebuilt;
        }
        const nextRejections = Array.isArray(prev.learn_rejections)
          ? prev.learn_rejections
              .filter((r) => r && !isSelfName(r.machine))
              .map((r) => ({ ...r, reported_by: mapLocalHop(r.reported_by) }))
          : prev.learn_rejections;
        const nextDisagreements = Array.isArray(prev.disagreements)
          ? prev.disagreements
              .filter((d) => d && !isSelfName(d.machine))
              .map((d) => ({
                ...d,
                reports: Array.isArray(d.reports)
                  ? d.reports.map((r) => (r ? { ...r, reported_by: mapLocalHop(r.reported_by) } : r))
                  : d.reports,
              }))
          : prev.disagreements;
        const nextState = {
          ...prev,
          nodes: nextNodes,
          routes: nextRoutes,
          learn_rejections: nextRejections,
          disagreements: nextDisagreements,
        };
        nodeInfoRef.current = nextNodes[0] || null;
        return nextState;
      });
      capsStore.ensure(realName).catch(() => {});
    },
    [link, applyLocalNodeMigration, capsStore],
  );

  const refreshFleet = useCallback(
    async (activeNodeInfo, options = {}) => {
      const targetNode = activeNodeInfo || nodeInfoRef.current;
      if (!targetNode) return;
      if (options.background && refreshInFlightRef.current) return;

      if (refreshAbortRef.current) {
        refreshAbortRef.current.abort();
      }
      const ctrl = new AbortController();
      refreshAbortRef.current = ctrl;
      refreshInFlightRef.current = true;
      setRefreshing(true);

      let settled = null;
      const baseSnap = options.initialSnapshot !== undefined ? options.initialSnapshot : snapshotRef.current;

      try {
        await refreshFleetProgressive({
          link,
          localNode: targetNode.node,
          isLocalComputer: Boolean(targetNode.isLocalComputer),
          nodeNamePending: Boolean(targetNode.nodeNamePending),
          initialMachines: baseSnap?.machines || [],
          cachedAt: baseSnap?.cachedAt ?? null,
          forceOffline: Boolean(options.forceOffline),
          checkOffline: settingsRef.current.checkOffline !== false,
          waking: wakePendingRef.current,
          // The way to the other machines can come back a little after the network.
          offlineRecheckMs: Date.now() - onlineAtRef.current < ONLINE_AGAIN_MS ? 0 : undefined,
          signal: ctrl.signal,
          onLocalNodeResolved: handleLocalNodeResolved,
          onUpdate(next) {
            if (ctrl.signal.aborted) return;
            setSnapshot(next);
            if (next.heard) setFleetError((prev) => (isCutOff(prev) ? null : prev));
          },
          onSettled(finalSnap) {
            if (ctrl.signal.aborted) return;
            settled = finalSnap;
            // What went wrong is said until the fleet answers again, not taken away by every new try.
            setFleetError(finalSnap.error);
            if (link.kind !== 'mock') {
              const activeName = nodeInfoRef.current?.node || targetNode.node;
              if (isRealMachineName(activeName)) {
                persistentCache.set('fleet', serializeFleetCache(activeName, finalSnap.machines));
              }
            }
          },
        });
      } catch (err) {
        if (!ctrl.signal.aborted) setFleetError(err);
      } finally {
        if (refreshAbortRef.current === ctrl) {
          refreshAbortRef.current = null;
          refreshInFlightRef.current = false;
          setRefreshing(false);
        }
      }
      // Undefined where a newer refresh took over: that one has the answer.
      return ctrl.signal.aborted ? undefined : settled;
    },
    [link, persistentCache, handleLocalNodeResolved],
  );

  const handleAcceptIdentityChange = useCallback(
    async (nodeName, fingerprints) => {
      if (typeof link.acceptIdentityChange !== 'function') return;
      const next = await link.acceptIdentityChange(nodeName, fingerprints);
      if (next) mergeBackendState(next);
      refreshFleet(nodeInfoRef.current, { background: true });
    },
    [link, mergeBackendState, refreshFleet],
  );

  const handleDismissIdentityChange = useCallback(
    async (nodeName) => {
      if (typeof link.dismissIdentityChange !== 'function') return;
      const next = await link.dismissIdentityChange(nodeName);
      if (next) mergeBackendState(next);
    },
    [link, mergeBackendState],
  );

  const hydrate = useCallback(
    async (nextState) => {
      nodeInfoRef.current = nextState?.nodes?.[0] || null;
      setLinkState(nextState);
      if (!nextState?.ready) {
        setBooting(false);
        return;
      }
      if (nextState.error && !isPairingError(nextState.error)) {
        setFleetError(nextState.error);
        setBooting(false);
        return;
      }
      const primary = nextState.nodes[0];
      if (isRealMachineName(primary.node)) {
        applyLocalNodeMigration(primary.node);
      }
      let cachedSnap = null;
      if (typeof link.initialFleetCache === 'function') {
        cachedSnap = hydrateFleetCache(link.initialFleetCache(), primary.node);
        if (cachedSnap) setSnapshot(cachedSnap);
      } else if (link.kind !== 'mock') {
        cachedSnap = hydrateFleetCache(persistentCache.get('fleet')?.value, primary.node);
        // Without it, the machines this device is connected to are all it knows, and all it can ask.
        if (!cachedSnap && nextState.nodes.length > 1) {
          const machines = nextState.nodes.map((n) => ({ name: n.node, thisNode: n === primary, isLocalComputer: n.isLocalComputer }));
          cachedSnap = hydrateFleetCache({ machines }, primary.node);
        }
        if (cachedSnap) setSnapshot(cachedSnap);
      }
      setBooting(false);

      capsStore.syncMachineMeta(primary.node, {
        version: primary.version || null,
        build: primary.build || null,
        reachable: primary.reachable !== false,
      });
      if (primary.reachable !== false) capsStore.ensure(primary.node).catch(() => {});

      refreshFleet(primary, { initialSnapshot: cachedSnap });
      triggerLearnInBackground();
      if (!startupAutoInstallRanRef.current && updateStateRef.current?.phase !== 'ready') {
        checkUpdatesQuietly();
      }
    },
    [link, capsStore, persistentCache, applyLocalNodeMigration, refreshFleet, triggerLearnInBackground, checkUpdatesQuietly],
  );

  // Once the first screen is up, load what the other screens need.
  useEffect(() => {
    if (!booting) loadOtherViews();
  }, [booting]);

  const linkReadyRef = useRef(Boolean(linkState?.ready));
  linkReadyRef.current = Boolean(linkState?.ready);
  const hydrateRef = useRef(hydrate);
  hydrateRef.current = hydrate;
  const showToastRef = useRef(showToast);
  useEffect(() => {
    const onLate = ({ detail: { message, error, until } }) => {
      if (!error) return showToastRef.current(message, { until });
      const why = plainErrorMessage(error, '', { technical: Boolean(settingsRef.current.technical), deviceNoun });
      return showToastRef.current([message, why].filter(Boolean).join(' '), { tone: 'error', late: true });
    };
    window.addEventListener('legion:late', onLate);
    return () => window.removeEventListener('legion:late', onLate);
  }, [deviceNoun]);
  showToastRef.current = showToast;
  const deviceNounRef = useRef(deviceNoun);
  deviceNounRef.current = deviceNoun;

  const pairingController = useMemo(() => {
    const ctrl = createPairingController({
      link,
      getDeviceNoun: () => deviceNounRef.current,
      isOnPairingScreen: () => {
        if (!linkReadyRef.current || pairingOpenRef.current) return true;
        const r = routeRef.current;
        return r?.section === 'settings' && r?.page === 'connections' && r?.sub === 'pair';
      },
      onPaired: ({ next, node, startedScreen, onPairingScreen }) => {
        setPairingOpen(false);
        setFleetError(null);
        capsStore.invalidate();
        folderChanges.clearCache();
        if (onPairingScreen) {
          if (startedScreen === 'settings') {
            goUp('#/settings/connections');
          } else {
            window.location.hash = '#/machines';
          }
          setPairNotice(
            next?.last_paired
              ? {
                  summary: next.last_paired,
                  screen: startedScreen === 'settings' ? 'connections' : 'machines',
                }
              : null,
          );
        }
        hydrateRef.current(next);
        // The notice on the next screen already says so.
        if (!(onPairingScreen && formatPairSyncNotice(next?.last_paired))) {
          showToastRef.current(node ? `Paired with ${node}` : 'Paired');
        }
      },
      onBackgroundOutcome: ({ kind, message, error, retryable, restorable }) => {
        if (kind === 'already_paired') {
          showToastRef.current(message, {
            tone: 'error',
            actionLabel: restorable ? 'Restore pairing' : null,
            onAction: restorable ? () => ctrl.restorePair() : null,
            ttlMs: 12000,
          });
          return;
        }
        if (kind === 'uncertain' || kind === 'not_finished') {
          showToastRef.current(message, {
            tone: 'error',
            actionLabel: retryable ? 'Try again' : null,
            onAction: retryable ? () => ctrl.retryPair() : null,
            ttlMs: 12000,
          });
          return;
        }
        const summary = plainErrorMessage(error, 'Pairing failed.', {
          technical: Boolean(settingsRef.current?.technical),
          deviceNoun: deviceNounRef.current,
        });
        showToastRef.current(summary, {
          tone: 'error',
          actionLabel: retryable ? 'Try again' : null,
          onAction: retryable ? () => ctrl.retryPair() : null,
          ttlMs: 10000,
        });
      },
    });
    return ctrl;
  }, [link, capsStore, folderChanges]);

  const [pairingState, setPairingState] = useState(() => pairingController.getState());

  useEffect(() => {
    setPairingState(pairingController.getState());
    return pairingController.subscribe(setPairingState);
  }, [pairingController]);

  // Feed fleet version/build/reachability into the per-machine capabilities store so build
  // upgrades and reconnects invalidate cached tool schemas automatically.
  useEffect(() => {
    if (!snapshot?.machines) return;
    for (const m of snapshot.machines) {
      if (m?.name) {
        capsStore.syncMachineMeta(m.name, {
          version: m.version || null,
          build: m.build || null,
          reachable: m.reachable,
        });
      }
    }
  }, [capsStore, snapshot]);

  // The tools of the machine used first, as its own list has them; until it answers, those it had
  // earlier in this session.
  const toolsNode = nodeInfo?.node || null;
  useLayoutEffect(() => {
    const key = `tools:${toolsNode}`;
    function read() {
      const listed = capsStore.getTools(toolsNode);
      if (listed.length > 0 && sessionCache.get(key)?.value !== listed) sessionCache.set(key, listed);
      setTools(sessionCache.get(key)?.value || NO_TOOLS);
    }
    read();
    return capsStore.subscribe(read);
  }, [capsStore, sessionCache, toolsNode]);

  // What the machines on screen let this device do. A list that could not be read is asked for again
  // with each refresh the machine answers.
  const isForAll = jumpOpen || ['actions', 'activity'].includes(route.section);
  useEffect(() => {
    for (const m of snapshot?.machines || []) {
      const isShown = isForAll || m.thisNode || [route.machine, shownRef.current?.name, powerFor].includes(m.name);
      const isDue = !capsStore.isKnown(m.name) && !(refreshing && capsStore.get(m.name).error);
      if (isShown && isOn(m) && isDue) capsStore.ensure(m.name).catch(() => {});
    }
  }, [capsStore, snapshot, refreshing, isForAll, route.machine, powerFor]);

  // What this device may do can be changed on a machine while the app is open. The machine used first and
  // the one on screen are asked with each refresh; their screens follow only where something changed.
  useEffect(() => {
    if (refreshing) return;
    const answering = (snapshotRef.current?.machines || []).filter((m) => m.reachable);
    const here = answering.find((m) => m.thisNode);
    const shown = answering.find((m) => m !== here && m.name === routeRef.current?.machine);
    if (shown) capsStore.checkAccess(shown.name);
    if (here) {
      capsStore.checkAccess(here.name).then((whoami) => {
        const known = nodeInfoRef.current;
        if (!whoami || known?.node !== here.name || !known.whoami || isSameAccess(whoami, known.whoami)) return;
        link.state().then(mergeBackendState, () => {});
      });
    }
  }, [link, capsStore, refreshing, mergeBackendState]);

  // Who this device is there is read at the start. A machine that was silent then is asked once it answers.
  const isFirstBack = nodeInfo?.reachable === false && Boolean(snapshot?.machines?.some((m) => m.thisNode && m.reachable));
  useEffect(() => {
    if (isFirstBack) link.state().then(mergeBackendState, () => {});
  }, [link, isFirstBack, mergeBackendState]);

  // Track any user interaction (including wheel/scroll) and subscribe to live updater state.
  // Startup auto-install runs once during boot before the first full screen renders — never on
  // subsequent live state pushes mid-session.
  useEffect(() => {
    const markInteracted = () => {
      userInteractedRef.current = true;
    };
    window.addEventListener('pointerdown', markInteracted, { passive: true, once: true });
    window.addEventListener('keydown', markInteracted, { passive: true, once: true });
    window.addEventListener('touchstart', markInteracted, { passive: true, once: true });
    window.addEventListener('wheel', markInteracted, { passive: true, once: true });
    window.addEventListener('scroll', markInteracted, { passive: true, capture: true, once: true });

    let alive = true;
    const unwatch =
      typeof link.watchUpdates === 'function'
        ? link.watchUpdates((st) => {
            if (!alive || !st) return;
            setUpdateState(st);
          })
        : () => {};

    return () => {
      alive = false;
      unwatch();
      window.removeEventListener('pointerdown', markInteracted);
      window.removeEventListener('keydown', markInteracted);
      window.removeEventListener('touchstart', markInteracted);
      window.removeEventListener('wheel', markInteracted);
      window.removeEventListener('scroll', markInteracted, { capture: true });
    };
  }, [link]);

  // Trigger periodic (6h) update checks only while the app is open and visible; pause timers
  // while hidden/suspended (returning to foreground checks once via resumeController when due).
  useEffect(() => {
    if (!linkState?.ready || typeof link.checkUpdates !== 'function') return;

    let periodicTimer = null;
    const stopPeriodic = () => {
      if (periodicTimer !== null) {
        window.clearInterval(periodicTimer);
        periodicTimer = null;
      }
    };
    const syncPeriodic = () => {
      if (isForegroundVisible(link)) {
        if (periodicTimer === null) {
          periodicTimer = window.setInterval(() => {
            if (isForegroundVisible(link)) {
              checkUpdatesQuietly();
            } else {
              stopPeriodic();
            }
          }, PERIODIC_CHECK_INTERVAL_MS);
        }
      } else {
        stopPeriodic();
      }
    };

    syncPeriodic();
    const unsubVis = subscribeForegroundVisibility(link, syncPeriodic);

    return () => {
      unsubVis();
      stopPeriodic();
    };
  }, [link, linkState?.ready, checkUpdatesQuietly]);

  useEffect(() => {
    if (
      !linkState?.ready ||
      typeof link.checkUpdates !== 'function' ||
      updateState?.phase !== 'error' ||
      updateState?.failed_update
    ) {
      return;
    }
    let retryTimer = null;
    const stopRetry = () => {
      if (retryTimer !== null) {
        window.clearTimeout(retryTimer);
        retryTimer = null;
      }
    };
    const syncRetry = () => {
      if (isForegroundVisible(link)) {
        if (retryTimer === null) {
          retryTimer = window.setTimeout(() => {
            retryTimer = null;
            if (isForegroundVisible(link)) {
              checkUpdatesQuietly();
            }
          }, ERROR_RETRY_INTERVAL_MS);
        }
      } else {
        stopRetry();
      }
    };
    syncRetry();
    const unsubVis = subscribeForegroundVisibility(link, syncRetry);
    return () => {
      unsubVis();
      stopRetry();
    };
  }, [link, linkState?.ready, updateState?.phase, updateState?.failed_update, updateState?.last_checked_at, checkUpdatesQuietly]);

  useEffect(() => {
    let alive = true;
    (async () => {
      // Check for an already-downloaded update BEFORE calling link.state() / painting the first
      // full screen so startup auto-install runs only at launch with zero native calls in flight.
      if (
        typeof link.updateState === 'function' &&
        !startupAutoInstallRanRef.current &&
        !firstScreenShownRef.current
      ) {
        try {
          const initialUpdate = await link.updateState();
          if (!alive) return;
          if (initialUpdate) {
            setUpdateState(initialUpdate);
            if (
              typeof link.maybeAutoInstall === 'function' &&
              isSafeForAutoInstall({
                updateState: initialUpdate,
                trigger: 'startup',
                userInteracted: userInteractedRef.current,
                firstScreenShown: firstScreenShownRef.current,
                hasOpenSheet: Boolean(
                  confirmRequestRef.current ||
                    whatIsNewOpenRef.current ||
                    filesSheetRef.current ||
                    wakeSheetOpenRef.current,
                ),
                hasCommandDraft: anyDraft((d) => d.cmd?.trim()),
                isRunningCommand: anyDraft((d) => d.running),
                activeCalls: activeCallsRef.current + activeTransfersCountRef.current,
                isPairingOpen: Boolean(pairingOpenRef.current),
                isResuming: resumingRef.current,
              })
            ) {
              startupAutoInstallRanRef.current = true;
              const isMock = Boolean(link.mockFlags);
              if (!isMock) setStartupUpdating(true);
              try {
                const res = await link.maybeAutoInstall('startup');
                if (!alive) return;
                if (res) setUpdateState(res);
                if (!isMock && res?.phase === 'installing') {
                  return;
                }
              } catch {
                // Fall through to normal startup on auto-install error.
              }
              if (alive) setStartupUpdating(false);
            }
          }
        } catch {
          // Ignore updateState errors during boot.
        }
      }

      if (!alive) return;
      firstScreenShownRef.current = true;

      const { token } = extractHashToken(window.location.hash);
      if (token && typeof link.setToken === 'function') {
        window.history.replaceState(null, '', window.location.pathname + window.location.search + '#/machines');
        setRoute(parseRoute('#/machines'));
        try {
          const next = await link.setToken(token);
          if (alive) await hydrate(next);
          return;
        } catch (err) {
          const fallback = await link.state().catch(() => ({ ready: false, nodes: [] }));
          if (alive) {
            setLinkState({ ...fallback, error: err });
            setBooting(false);
          }
          return;
        }
      }
      const answer = link.state();
      // Drawing a screen of machines holds up the calls that ask for the real ones. They go first.
      const show = window.setTimeout(() => setShowRemembered(true), ASK_BEFORE_DRAWING_MS);
      const st = await answer
        .catch((error) => ({ ready: false, nodes: [], error }))
        .finally(() => window.clearTimeout(show));
      if (alive) await hydrate(st);
    })();
    return () => {
      alive = false;
      if (refreshAbortRef.current) {
        refreshAbortRef.current.abort();
        refreshAbortRef.current = null;
      }
    };
  }, [link, hydrate]);

  // Poll on the user's configured interval only while visible; stop timers when hidden/suspended
  // and fire one immediate deduplicated refresh on return (never a burst).
  useEffect(() => {
    if (!linkState?.ready || !nodeInfo) return;

    const checkVisible = () => isForegroundVisible(link);
    let timer = null;

    const stopPollTimer = () => {
      if (timer !== null) {
        window.clearInterval(timer);
        timer = null;
      }
    };

    const restartPollTimer = () => {
      stopPollTimer();
      if (settings.refreshSeconds > 0 && checkVisible()) {
        timer = window.setInterval(() => {
          if (!checkVisible()) {
            stopPollTimer();
            return;
          }
          if (!resumeController.isResuming()) {
            resumeController.recordRefresh();
            refreshFleet(nodeInfo, { background: true });
          }
        }, settings.refreshSeconds * 1000);
      }
    };

    const resumeController = createForegroundResumeController({
      getVisibilityState: () => (checkVisible() ? 'visible' : 'hidden'),
      invalidateSessions:
        typeof link.invalidateSessions === 'function' ? () => link.invalidateSessions() : null,
      onResumingChange: (active) => {
        resumingRef.current = active;
      },
      onBackground: () => {
        stopPollTimer();
        if (
          typeof link.maybeAutoInstall === 'function' &&
          isSafeForAutoInstall({
            updateState: updateStateRef.current,
            trigger: 'background',
            hasOpenSheet: Boolean(
              confirmRequestRef.current ||
                whatIsNewOpenRef.current ||
                filesSheetRef.current ||
                wakeSheetOpenRef.current,
            ),
            hasCommandDraft: anyDraft((d) => d.cmd?.trim()),
            isRunningCommand: anyDraft((d) => d.running),
            activeCalls: activeCallsRef.current + activeTransfersCountRef.current,
            isPairingOpen: Boolean(pairingOpenRef.current),
            isResuming: resumingRef.current,
          })
        ) {
          link.maybeAutoInstall('background').catch(() => {});
        }
      },
      onInvalidate: () => {
        capsStore.invalidate();
      },
      onRefresh: () => {
        refreshFleet(nodeInfo, { background: true });
        // A machine's lists are read once when they open, so coming back reads them again. Its
        // Overview reads by itself as soon as it is seen.
        const at = routeRef.current;
        const inMachine = at?.section === 'machines' && at.machine && at.tab && at.tab !== 'overview';
        if (inMachine || at?.section === 'activity') screenRefreshRef.current?.({ fleetAsked: true });
        restartPollTimer();
      },
      onCheckUpdates: () => {
        if (
          shouldCheckOnResume(updateStateRef.current?.last_checked_at, Date.now(), {
            phase: updateStateRef.current?.phase,
          })
        ) {
          checkUpdatesQuietly();
        }
      },
    });

    const onVisibilityChange = () => {
      if (!checkVisible()) stopPollTimer();
      resumeController.handleVisibilityChange().catch(() => {});
    };

    const unsubNativeResume =
      typeof link.onAppResume === 'function'
        ? link.onAppResume(() => {
            resumeController.handleNativeResume().catch(() => {});
          })
        : () => {};

    const unsubNativeSuspend =
      typeof link.onAppSuspend === 'function'
        ? link.onAppSuspend(() => {
            stopPollTimer();
            resumeController.handleVisibilityChange().catch(() => {});
          })
        : () => {};

    const onFocus = () => {
      if (checkVisible()) resumeController.handleFocus();
    };

    restartPollTimer();

    const onOnline = () => {
      onlineAtRef.current = Date.now();
      if (checkVisible()) refreshFleet(nodeInfo);
    };
    // Also when it is not: that tells a machine that is off from a device without a network.
    const onSilent = () => {
      if (checkVisible()) refreshFleet(nodeInfo, { background: true });
    };
    window.addEventListener('online', onOnline);
    window.addEventListener('offline', onSilent);
    window.addEventListener('legion:silent', onSilent);
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onVisibilityChange);
    return () => {
      stopPollTimer();
      resumingRef.current = false;
      unsubNativeResume();
      unsubNativeSuspend();
      window.removeEventListener('online', onOnline);
      window.removeEventListener('offline', onSilent);
      window.removeEventListener('legion:silent', onSilent);
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  }, [link, capsStore, linkState?.ready, nodeInfo, refreshFleet, settings.refreshSeconds, checkUpdatesQuietly]);

  const registerPopStateInterceptor = useCallback((fn) => {
    popStateInterceptorRef.current = typeof fn === 'function' ? fn : null;
    return () => {
      if (popStateInterceptorRef.current === fn) {
        popStateInterceptorRef.current = null;
      }
    };
  }, []);

  const openConfirm = useCallback((req) => {
    if (filesSheetHistoryRef.current) {
      setFilesSheet(null);
      filesSheetHistoryRef.current = false;
      if (!sheetHistoryRef.current) {
        window.history.replaceState({ legionSheet: true }, '');
        sheetHistoryRef.current = true;
      } else {
        window.history.back();
      }
    } else if (!sheetHistoryRef.current) {
      pushOver({ legionSheet: true });
      sheetHistoryRef.current = true;
    }
    setConfirmRequest(req);
  }, []);

  /** `then` may go to another screen, which has to wait until the sheet's entry is gone. */
  const closeConfirm = useCallback((next = null) => {
    // Buttons hand over their click event.
    const then = typeof next === 'function' ? next : null;
    setConfirmRequest(null);
    if (sheetHistoryRef.current) {
      sheetHistoryRef.current = false;
      if (then) window.addEventListener('popstate', () => window.setTimeout(then), { once: true });
      popOverlay();
    } else {
      then?.();
    }
  }, []);

  const commandRunsApi = useMemo(
    () => ({
      setDraft(machineName, patch) {
        setCommandDrafts((prev) => {
          const now = prev[machineName] || {};
          return { ...prev, [machineName]: { ...now, ...(typeof patch === 'function' ? patch(now) : patch) } };
        });
      },
      appendRun(machineName, entry) {
        setCommandRunsByMachine((prev) => ({
          ...prev,
          [machineName]: [...(prev[machineName] || []), entry].slice(-25),
        }));
      },
      clearRuns(machineName) {
        setCommandRunsByMachine((prev) => ({
          ...prev,
          [machineName]: (prev[machineName] || []).filter((run) => run.status === 'running'),
        }));
      },
      updateRun(machineName, runId, updater) {
        setCommandRunsByMachine((prev) => {
          const list = prev[machineName] || [];
          return {
            ...prev,
            [machineName]: list.map((item) => (item.id === runId ? updater(item) : item)),
          };
        });
      },
    }),
    [],
  );

  const markWakeSent = useCallback((name) => {
    if (!name) return;
    setWakeSentAt((prev) => ({ ...prev, [name]: Date.now() }));
  }, []);

  useEffect(() => {
    const entries = Object.entries(wakeSentAt);
    if (entries.length === 0) return;
    const now = Date.now();
    const reachableNames = new Set(
      (snapshot?.machines || []).filter((m) => m.reachable).map((m) => m.name),
    );
    let changed = false;
    const next = {};
    let soonestMs = Infinity;
    for (const [name, ts] of entries) {
      const remaining = WAKE_TTL_MS - (now - ts);
      if (reachableNames.has(name) || remaining <= 0) {
        changed = true;
      } else {
        next[name] = ts;
        if (remaining < soonestMs) soonestMs = remaining;
      }
    }
    if (changed) {
      setWakeSentAt(next);
      return;
    }
    const timer = window.setTimeout(() => {
      const t = Date.now();
      setWakeSentAt((prev) => {
        let dirty = false;
        const filtered = {};
        for (const [name, ts] of Object.entries(prev)) {
          if (t - ts >= WAKE_TTL_MS) dirty = true;
          else filtered[name] = ts;
        }
        return dirty ? filtered : prev;
      });
    }, Math.max(250, soonestMs + 50));
    return () => window.clearTimeout(timer);
  }, [wakeSentAt, snapshot]);

  const wakePendingSet = useMemo(() => {
    const now = Date.now();
    const out = new Set();
    for (const [name, ts] of Object.entries(wakeSentAt)) {
      if (now - ts < WAKE_TTL_MS) out.add(name);
    }
    if (wakeUiState?.wakingMachines) {
      for (const name of wakeUiState.wakingMachines) out.add(name);
    }
    return out;
  }, [wakeSentAt, wakeUiState]);

  const wakePendingRef = useRef(wakePendingSet);
  wakePendingRef.current = wakePendingSet;

  // Every reply of a refresh is one sample of the machines' traces, whichever screen is open.
  useMemo(
    () => recordFleetLoad(snapshot?.machines, { refreshMs: settings.refreshSeconds * 1000 }),
    [snapshot, settings.refreshSeconds],
  );

  const handleUpdateMachineSys = useCallback((machineName, sys) => {
    if (!machineName || !sys) return;
    setSnapshot((prev) => {
      if (!prev || !Array.isArray(prev.machines)) return prev;
      let changed = false;
      const nextMachines = prev.machines.map((m) => {
        if (m.name !== machineName) return m;
        changed = true;
        return {
          ...m,
          reachable: true,
          status: 'answering',
          asking: false,
          unanswered: false,
          lastSeenAt: Date.now(),
          sys,
        };
      });
      return changed ? { ...prev, machines: nextMachines } : prev;
    });
  }, []);

  // Shared "Wake it and continue" controller (one wake and one sheet per machine).
  const wakeController = useMemo(() => {
    const customClock =
      typeof window !== 'undefined' && window.__LEGION_TEST_WAKE_CLOCK__
        ? window.__LEGION_TEST_WAKE_CLOCK__
        : undefined;
    const ctrl = createWakeController({
      link,
      clock: customClock,
      isVisible: () => isForegroundVisible(link),
      getMachines: () => snapshotRef.current?.machines || [],
      getLocalNode: () => nodeInfoRef.current?.node || null,
      getAllowedSet: () => allowedSetRef.current,
      onWakeSent(machineName) {
        markWakeSent(machineName);
      },
      onWakeTimeout(machineName) {
        setWakeSentAt((prev) => {
          if (!prev[machineName]) return prev;
          const next = { ...prev };
          delete next[machineName];
          return next;
        });
      },
      onWakeFailed(machineName, err) {
        sayLate(`Waking ${machineName}`, err);
      },
      onMachineAwake(machineName) {
        const prev = snapshotRef.current;
        const next = prev && {
          ...prev,
          machines: (prev.machines || []).map((m) =>
            m.name === machineName
              ? { ...m, reachable: true, status: 'answering', asking: false, unanswered: false, error: null, reason: null }
              : m,
          ),
        };
        // What waited runs right after this, and the refresh starts from here: neither may still find it off.
        snapshotRef.current = next;
        setSnapshot(next);
        // The screen that opens now would ask what it can do before this was forgotten, and then again.
        capsStore.syncMachineMeta(machineName, { reachable: true });
        refreshFleet(nodeInfoRef.current, { forceOffline: true });
      },
      onBackgroundComplete({ machine, kind }) {
        const noun = kind === 'transfer' ? 'Transfer' : kind === 'command' ? 'Command' : 'Action';
        showToast(`${noun} started on ${machine}.`, {
          actionLabel: 'Activity',
          actionHref: '#/activity',
        });
      },
    });
    return ctrl;
  }, [link, capsStore, markWakeSent, refreshFleet, showToast]);

  wakeControllerRef.current = wakeController;

  useEffect(() => {
    setDefaultWakeController(wakeController);
    setWakeUiState(wakeController.getState());
    const unsub = wakeController.subscribe((st) => setWakeUiState(st));
    const unsubVis = subscribeForegroundVisibility(link, () => wakeController.onVisibilityChange());
    return () => {
      unsubVis();
      unsub();
      wakeController.dispose();
      setDefaultWakeController(null);
    };
  }, [wakeController, link]);

  useEffect(() => wakeController.onMachinesChange(), [wakeController, snapshot]);

  const ensureAwakeMachine = useCallback(
    // One that is being woken already is waited for. Nothing asks again whether to wake it.
    (machine, options) =>
      wakeController.ensureAwake(machine, { ...options, immediate: options?.immediate || wakePendingRef.current.has(machine?.name) }),
    [wakeController],
  );

  const cancelPower = useCallback(
    async (machine) => {
      try {
        const res = await callWithTimeout(link, 'power.cancel', {}, { on: machine.name }, ACTION_TIMEOUT_MS);
        if (res?.cancelled === false) {
          showToast(`There was nothing left to cancel on ${machine.name}.`, { tone: 'error' });
        } else {
          showToast(`${machine.name} stays on`);
        }
      } catch (err) {
        showToast(
          plainErrorMessage(err, `Could not cancel on ${machine.name}.`, {
            technical: Boolean(settingsRef.current?.technical),
            deviceNoun,
          }),
          { tone: 'error' },
        );
      }
      refreshFleet(nodeInfoRef.current);
    },
    [link, showToast, refreshFleet, deviceNoun],
  );

  /** Carries out one power choice: waking starts at once, everything else asks first. */
  const requestPower = useCallback(
    (machine, choice) => {
      if (choice.tool === 'power.wake') {
        ensureAwakeMachine(machine, { kind: 'wake', immediate: true, forgettable: true });
        return;
      }
      const allowed = allowedOnMachine(machine.name);
      const canCancel = !allowed || allowed.has('power.cancel');
      openConfirm(
        powerRequest({
          machine,
          choice,
          link,
          onDone(result) {
            showToast(
              pendingSentence(machine.name, result),
              canCancel ? { actionLabel: 'Cancel', onAction: () => cancelPower(machine) } : {},
            );
            refreshFleet(nodeInfoRef.current);
          },
        }),
      );
    },
    [link, allowedOnMachine, ensureAwakeMachine, openConfirm, cancelPower, showToast, refreshFleet],
  );

  useEffect(() => onOpenPower(setPowerFor), []);

  // A link to a machine's power opens its menu over the machine's screen.
  useLayoutEffect(() => {
    if (!route.power) return;
    const plain = { ...route, power: false };
    window.history.replaceState(window.history.state, '', routeHref(plain));
    lastHashRef.current = window.location.hash;
    setRoute(plain);
    setPowerWanted(route.machine);
  }, [route]);

  // What can be done about a machine that is off, silent or refuses stands on its page. What was opened
  // while it was asked stays in front.
  useLayoutEffect(() => {
    if (!powerWanted || !snapshot?.machines?.length) return;
    const machine = snapshot.machines.find((m) => m.name === powerWanted);
    if (machine && !machine.reachable && !machine.unanswered && (machine.asking || machine.status === 'asking')) return;
    setPowerWanted(null);
    const isCovered = document.querySelector('.scrim, dialog[open]');
    if (machine?.reachable && !machineRefused(machine) && !isCovered) setPowerFor(powerWanted);
  }, [powerWanted, snapshot]);

  // On that screen already, such a link only opens the menu: nothing to go back from.
  function onShellClick(e) {
    if (e.defaultPrevented || e.button || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    const hash = e.target.closest?.('a[href^="#/"]')?.hash;
    if (filesSelecting && hash && hash !== window.location.hash) {
      // Replace the temporary selection entry so Back reaches the original folder.
      e.preventDefault();
      filesActions.pushHref(hash);
      return;
    }
    const target = parseRoute(hash);
    if (!target.power || target.machine !== (routeRef.current?.machine || null)) return;
    e.preventDefault();
    setPowerFor(target.machine);
  }

  const filesActions = useMemo(
    () => ({
      folderPositions: new Map(),
      get confirmation() { return confirmRequestRef.current; },
      get sheet() { return filesSheetRef.current; },
      get selectedPaths() { return filesSelectedPathsRef.current; },
      closeConfirm,
      pushHref(href) {
        const pushDirect = (targetHref) => {
          const cur = filesRouteOf(routeRef.current);
          if (targetHref && targetHref !== window.location.hash) {
            const parsedTarget = parseRoute(targetHref);
            const sameUnderlyingRoute =
              Boolean(parsedTarget.viewer) &&
              !cur?.viewer &&
              parsedTarget.section === cur?.section &&
              parsedTarget.view === cur?.view &&
              parsedTarget.machine === cur?.machine &&
              parsedTarget.path === cur?.path;
            if (filesSheetHistoryRef.current || filesSelectHistoryRef.current) {
              setFilesSheet(null);
              filesSheetHistoryRef.current = false;
              filesHistoryDepthRef.current += 1;
              viewerHistoryPushedRef.current = sameUnderlyingRoute;
              window.history.replaceState(sameUnderlyingRoute ? { legionViewerOverlay: true } : null, '', targetHref);
              window.dispatchEvent(new HashChangeEvent('hashchange'));
              return;
            }
            filesHistoryDepthRef.current += 1;
            viewerHistoryPushedRef.current = sameUnderlyingRoute;
            window.history.pushState(sameUnderlyingRoute ? { legionViewerOverlay: true } : null, '', targetHref);
            window.dispatchEvent(new HashChangeEvent('hashchange'));
          }
        };
        if (href) {
          const parsed = parseRoute(href);
          if (parsed.section === 'files' && parsed.machine) {
            const targetMachine = (snapshotRef.current?.machines || []).find(
              (m) => m.name === parsed.machine,
            );
            const target = parsed.viewer?.path || parsed.path;
            if (targetMachine && !targetMachine.reachable && mayWake(targetMachine, allowedSetRef.current)) {
              wakeControllerRef.current?.ensureAwake(targetMachine, {
                kind: 'files',
                immediate: wakePendingRef.current.has(targetMachine.name),
                label: target && target !== '~' ? `open ${folderDisplayName(target)}` : 'open its files',
                onContinue: () => pushDirect(href),
              });
              return;
            }
          }
        }
        pushDirect(href);
      },
      closeViewer() {
        const cur = routeRef.current;
        const folderHref = routeHref({ ...cur, viewer: null });
        // Whichever sheet lies over it goes with it.
        const hadSheet = sheetHistoryRef.current || filesSheetHistoryRef.current;
        if (hadSheet) {
          sheetHistoryRef.current = false;
          filesSheetHistoryRef.current = false;
          setConfirmRequest(null);
          setFilesSheet(null);
        }
        if (viewerHistoryPushedRef.current) {
          viewerHistoryPushedRef.current = false;
          leaveEntry(hadSheet ? 2 : 1);
          return;
        }
        if (hadSheet) {
          // Deep-linked or cross-route viewer behind a confirm sheet: pop the sheet entry and
          // replace the viewer entry in place so no history entry points at the deleted file.
          pendingReplaceAfterPopRef.current = folderHref;
          window.history.back();
          return;
        }
        window.history.replaceState(null, '', folderHref);
        window.dispatchEvent(new HashChangeEvent('hashchange'));
      },
      openSheet(nextSheet) {
        if (!filesSheetHistoryRef.current) {
          // A step back inside the sheet lands on this entry, which must not end the selection below it.
          const { legionFolder, legionFilesSelect } = history.state || {};
          pushOver({ legionFilesSheet: true, legionFolder, legionFilesSelect });
          filesSheetHistoryRef.current = true;
        }
        setFilesSheet(nextSheet);
      },
      closeSheet() {
        setFilesSheet(null);
        if (filesSheetHistoryRef.current) {
          filesSheetHistoryRef.current = false;
          popOverlay();
        }
      },
      startSelect(initialPath) {
        if (filesSheetHistoryRef.current) {
          setFilesSheet(null);
          filesSheetHistoryRef.current = false;
          if (!filesSelectHistoryRef.current) {
            window.history.replaceState({ legionFilesSelect: true, legionFolder: history.state?.legionFolder }, '');
            filesSelectHistoryRef.current = true;
          } else {
            window.history.back();
          }
        } else if (!filesSelectHistoryRef.current) {
          window.history.pushState({ legionFilesSelect: true, legionFolder: history.state?.legionFolder }, '');
          filesSelectHistoryRef.current = true;
        }
        if (toastRef.current?.tone !== 'error' && !lastingToastsRef.current.includes(toastRef.current)) clearToast();
        setFilesSelecting(true);
        setFilesSelectedPaths(initialPath instanceof Set ? initialPath : new Set(initialPath ? [initialPath] : []));
      },
      endSelect() {
        setFilesSelecting(false);
        setFilesSelectedPaths(new Set());
        if (filesSelectHistoryRef.current) {
          filesSelectHistoryRef.current = false;
          popOverlay();
        }
      },
      finishBulkAction() {
        setFilesSheet(null);
        setFilesSelecting(false);
        setFilesSelectedPaths(new Set());
        let pops = 0;
        if (filesSheetHistoryRef.current) {
          filesSheetHistoryRef.current = false;
          pops += 1;
        }
        if (filesSelectHistoryRef.current) {
          filesSelectHistoryRef.current = false;
          pops += 1;
        }
        if (pops > 0) {
          leaveEntry(pops);
        }
      },
      toggleSelect(path) {
        setFilesSelectedPaths((prev) => toggleSelection(prev, path));
      },
      toggleSelectAll(entries) {
        setFilesSelectedPaths((prev) => {
          if (prev.size >= (entries || []).length && prev.size > 0) return new Set();
          return selectAllEntries(entries);
        });
      },
      pruneSelection(validPaths) {
        setFilesSelectedPaths((prev) => {
          if (!prev || prev.size === 0) return prev;
          let changed = false;
          const next = new Set();
          for (const p of prev) {
            if (validPaths.has(p)) next.add(p);
            else changed = true;
          }
          return changed ? next : prev;
        });
      },
      setSortPref(pref) {
        writeSortPreference(safeLocalStorage(), pref);
        setFilesSortPref(pref);
      },
      setKindFilter(kind) {
        setFilesKindFilter(kind ? String(kind) : '');
      },
      setShowHidden(val) {
        setFilesShowHidden(Boolean(val));
      },
      setViewModeOverride(mode) {
        setFilesViewModeOverride(mode);
      },
      setResolvedViewMode(mode) {
        setFilesResolvedViewMode(mode);
      },
      setMeta(meta) {
        setFilesMeta((prev) => ({ ...prev, ...meta }));
      },
      setSearchSummary(summary) {
        setFilesSearchSummary(summary);
      },
      registerHandlers(handlers) {
        filesBulkHandlersRef.current = handlers || {};
      },
      bulkSend(machine, items) {
        filesBulkHandlersRef.current.onBulkSend?.(machine, items);
      },
      bulkDownload(machine, items) {
        filesBulkHandlersRef.current.onBulkDownload?.(machine, items);
      },
      bulkStar(machine, items) {
        filesBulkHandlersRef.current.onBulkStar?.(machine, items);
      },
      bulkDelete(machine, items) {
        filesBulkHandlersRef.current.onBulkDelete?.(machine, items);
      },
    }),
    [],
  );

  const handleShowDeviceTransferInFolder = useCallback(
    async (transfer) => {
      if (!transfer || typeof link.showTransferInFolder !== 'function') return;
      try {
        await link.showTransferInFolder(transfer.id);
      } catch (err) {
        showToast(
          err?.code === 'not_found'
            ? `No longer on this ${deviceNoun}.`
            : plainErrorMessage(err, "Couldn't show this download in its folder.", {
                technical: Boolean(settingsRef.current?.technical),
                deviceNoun,
              }),
          { tone: 'error' },
        );
      }
    },
    [link, showToast, deviceNoun],
  );

  const handleOpenDeviceTransfer = useCallback(
    async (transfer) => {
      if (!transfer) return;
      if (typeof link.openTransfer === 'function') {
        try {
          const res = await link.openTransfer(transfer.id);
          if (res?.viewer?.machine && res?.viewer?.path) {
            const dir = parentFilePath(res.viewer.path) || '~';
            filesActions.pushHref(
              routeHref({
                section: 'files',
                view: 'folder',
                machine: res.viewer.machine,
                path: dir,
                viewer: { machine: res.viewer.machine, path: res.viewer.path },
              }),
            );
          }
          return;
        } catch (err) {
          showToast(
            err?.code === 'not_found'
              ? `No longer on this ${deviceNoun}.`
              : plainErrorMessage(err, 'Could not open this download.', {
                  technical: Boolean(settingsRef.current?.technical),
                  deviceNoun,
                }),
            { tone: 'error' },
          );
          return;
        }
      }
      if (transfer.machine && transfer.path) {
        const dir = parentFilePath(transfer.path) || '~';
        filesActions.pushHref(
          routeHref({
            section: 'files',
            view: 'folder',
            machine: transfer.machine,
            path: dir,
            viewer: { machine: transfer.machine, path: transfer.path },
          }),
        );
      }
    },
    [link, filesActions, showToast],
  );

  const machines = snapshot?.machines || [];
  const selectedMachine = route.machine
    ? machines.find((m) => m.name === route.machine) || null
    : null;

  const isFilesRoot = route.section === 'files' && route.view === 'home' && !route.viewer;
  // The implicit desktop folder disappears on the phone Files home screen.
  useEffect(() => {
    if (isFilesRoot && !wide && filesSelecting && !filesSheet) filesActions.endSelect();
  }, [isFilesRoot, wide, filesSelecting, filesSheet, filesActions]);
  const isFilesFolder = route.section === 'files' && route.view === 'folder';
  const isFilesSearch = route.section === 'files' && route.view === 'search';

  const isRootPlace =
    (route.section === 'machines' && !route.machine) ||
    isFilesRoot ||
    (route.section === 'activity' && !route.jobId);

  const inMachinePhone = !wide && route.section === 'machines' && Boolean(route.machine);
  const isPhoneCommand =
    inMachinePhone &&
    route.tab === 'command' &&
    mayCommand(commandAccess(allowedOnMachine(route.machine))) &&
    Boolean(selectedMachine && hasCommandLine(selectedMachine, allowedSet, commandDrafts[selectedMachine.name]));
  const filesRoute = useMemo(() => filesRouteOf(route), [route]);
  const isPhoneMachineFiles =
    inMachinePhone && route.tab === 'files' && Boolean(selectedMachine?.reachable);
  // On a wide window adding a project to a machine happens in that machine's own pane.
  const projectsFor =
    wide && route.section === 'actions' && route.action === 'add-project'
      ? machines.find((m) => m.name === route.item)?.name || null
      : null;
  const place = projectsFor ? 'machines' : route.section;
  const showsFirst = wide && ((place === 'machines' && !projectsFor && !route.machine) || (place === 'files' && route.view === 'home'));
  shownRef.current = showsFirst ? pickShown(machines, shownRef.current) : null;
  const shownName = shownRef.current?.name || null;
  const isWideSplitHost =
    wide &&
    (place === 'machines' ||
      route.section === 'files' ||
      route.section === 'activity' ||
      route.section === 'settings' ||
      (route.section === 'actions' && Boolean(route.allTools)));
  // Nothing to search or sort in a folder that cannot be reached.
  const folderMachine = isFilesFolder ? machines.find((m) => m.name === route.machine) : null;
  const folderAway =
    isFilesFolder &&
    (folderMachine ? !folderMachine.reachable : machines.length > 0 && route.machine !== PENDING_LOCAL_MACHINE_NAME);
  const hasFilesDock =
    (route.section === 'files' && !folderAway &&
      !wide && (filesSelecting || isFilesRoot || isFilesFolder || isFilesSearch)) ||
    isPhoneMachineFiles;
  const hasDock = isPhoneCommand || hasFilesDock;

  // Hide bottom bar on phone for Settings, single-item detail pages, and Files selection mode.
  const showBottomNav =
    wide ||
    isRootPlace ||
    ((inMachinePhone || route.section === 'files') && !filesSelecting);

  function goBack() {
    // Opened from Jump to: back is where the person came from, not one level up.
    if (window.history.state?.legionFromJump && !filesSheet && !filesSelecting) {
      window.history.back();
      return;
    }
    if (filesSheet) {
      filesActions.closeSheet();
      return;
    }
    if (filesSelecting) {
      filesActions.endSelect();
      return;
    }
    if (route.section === 'files') {
      if (filesHistoryDepthRef.current > 0) {
        window.history.back();
        return;
      }
      const step = filesFallbackBackRoute(route);
      if (step?.action === 'navigate' && step.href) {
        window.location.hash = step.href;
        return;
      }
      if (window.history.length > 1) {
        window.history.back();
      } else {
        window.location.hash = '#/machines';
      }
      return;
    }
    if (route.section === 'machines' && route.machine) {
      if (route.jobId) {
        goUp(routeHref({ section: 'machines', machine: route.machine, tab: 'activity' }));
        return;
      }
      goUp('#/machines');
      return;
    }
    if (route.section === 'activity' && route.jobId) {
      goUp('#/activity');
      return;
    }
    if (route.section === 'actions') {
      if (route.allTools && route.tool) {
        goUp('#/actions/all');
        return;
      }
      // Opened from Settings, a machine or "Jump to": that is where Back leads.
      if (window.history.length > 1) window.history.back();
      else window.location.hash = route.action ? '#/settings' : '#/machines';
      return;
    }
    if (route.section === 'settings') {
      if (route.sub) {
        goUp(routeHref({ section: 'settings', page: route.page }));
        return;
      }
      if (route.page) {
        goUp('#/settings');
        return;
      }
      goUp('#/machines');
      return;
    }
    if (window.history.length > 1) {
      window.history.back();
    } else {
      window.location.hash = '#/machines';
    }
  }

  // Horizontal gestures: between places, between a machine's sections, and back from the edge.
  function finishHorizontalSwipe(start, endX, endY) {
    if (wide || !start || document.querySelector('.scrim, dialog[open]')) return;
    const selected = String(window.getSelection());
    if (selected && selected !== start.selected) return;

    const dx = endX - start.x;
    const dy = endY - start.y;
    const elapsedMs = Date.now() - start.t;

    const allowEdgeBack = !isRootPlace && !hasNativeEdgeBack();
    const swipe = classifyHorizontalSwipe({
      dx,
      dy,
      elapsedMs,
      startX: start.x,
      allowEdgeBack,
    });
    if (!swipe) return;

    if (swipe === 'edge-back') {
      goBack();
      return;
    }

    if (start.edgeBackOnly) return;

    if (isRootPlace) {
      const nextSection = stepTab(ROOT_SECTIONS, route.section, swipe);
      if (nextSection) {
        window.location.hash = routeHref({ section: nextSection });
      }
      return;
    }

    // Leaving the command line ends what runs on it, which takes more than a stroke.
    if (inMachinePhone && !filesSelecting && !document.querySelector('[data-hold]')) {
      const nextTab = route.jobId ? null : stepTab(MACHINE_TABS, route.tab, swipe);
      if (nextTab) openTab(route.machine, nextTab);
    }
  }

  function onMainTouchStart(e) {
    swipeRef.current = null;
    if (!e.touches || e.touches.length !== 1) {
      touchSwipeRef.current = null;
      return;
    }
    const t = e.touches[0];
    const allowEdgeBack =
      !wide && !isRootPlace && !hasNativeEdgeBack() && t.clientX <= EDGE_BACK_ZONE_PX;
    const ignored = shouldIgnoreSwipeTarget(e.target, mainRef.current);
    if (ignored && !allowEdgeBack) {
      touchSwipeRef.current = null;
      return;
    }
    // Own real touch swipes via touch events so browser pointercancel on links never drops edge-back.
    touchSwipeRef.current = {
      id: t.identifier,
      x: t.clientX,
      y: t.clientY,
      t: Date.now(),
      selected: String(window.getSelection()),
      edgeBackOnly: ignored && allowEdgeBack,
    };
  }

  function onMainTouchEnd(e) {
    const start = touchSwipeRef.current;
    touchSwipeRef.current = null;
    if (!start || !e.changedTouches) return;
    let touch = null;
    for (let i = 0; i < e.changedTouches.length; i += 1) {
      if (e.changedTouches[i].identifier === start.id) {
        touch = e.changedTouches[i];
        break;
      }
    }
    if (!touch) return;
    finishHorizontalSwipe(start, touch.clientX, touch.clientY);
  }

  function onMainTouchCancel() {
    touchSwipeRef.current = null;
  }

  function onMainPointerDown(e) {
    swipeRef.current = null;
    if (e.button > 0) return;
    const allowEdgeBack =
      !wide && !isRootPlace && !hasNativeEdgeBack() && e.clientX <= EDGE_BACK_ZONE_PX;
    const ignored = shouldIgnoreSwipeTarget(e.target, mainRef.current);
    if (ignored && !allowEdgeBack) return;
    swipeRef.current = {
      id: e.pointerId,
      x: e.clientX,
      y: e.clientY,
      t: Date.now(),
      selected: String(window.getSelection()),
      edgeBackOnly: ignored && allowEdgeBack,
    };
  }

  function onMainPointerUp(e) {
    const start = swipeRef.current;
    swipeRef.current = null;
    if (!start || start.id !== e.pointerId) return;
    finishHorizontalSwipe(start, e.clientX, e.clientY);
  }

  function onMainPointerCancel() {
    swipeRef.current = null;
  }

  const askFleet = useCallback(() => {
    triggerLearnInBackground();
    return refreshFleet(nodeInfoRef.current, { forceOffline: true });
  }, [refreshFleet, triggerLearnInBackground]);
  const cutOff = isCutOff(fleetError);
  // Also with Refresh set to Manual: an answer that was lost is not for the person to ask for again.
  useAskAgain(cutOff || machines.some((m) => m.unanswered) ? {} : null, () => refreshFleet(nodeInfoRef.current, { background: true }));

  const handlePullRefresh = useCallback(async () => {
    if (typeof screenRefreshRef.current === 'function') {
      await screenRefreshRef.current();
      return;
    }
    const cur = routeRef.current;
    if (cur?.section === 'settings') {
      if (cur.page === 'about' && typeof link.checkUpdates === 'function') {
        await checkUpdatesQuietly();
      }
      if (typeof link.state === 'function') {
        const st = await link.state().catch(() => null);
        if (st) mergeBackendState(st);
      }
      await refreshFleet(nodeInfoRef.current, { background: true });
      return;
    }
    if (cur?.section === 'actions') {
      const primary = nodeInfoRef.current?.node;
      if (primary) {
        capsStore.invalidate(primary);
        await capsStore.ensure(primary, { force: true }).catch(() => null);
      }
      await refreshFleet(nodeInfoRef.current, { forceOffline: true });
      return;
    }
    await askFleet();
  }, [link, capsStore, checkUpdatesQuietly, mergeBackendState, refreshFleet, askFleet]);

  const pullDisabled = Boolean(
    confirmRequest ||
      whatIsNewOpen ||
      pairingOpen ||
      filesSheet ||
      route.viewer ||
      filesSelecting ||
      wakeUiState?.sheet,
  );

  const canJump = linkState?.ready && !booting && !pullDisabled && !musicOverlayOpen;
  const openJump = useCallback(() => {
    if (!canJump || document.querySelector('.scrim, dialog[open], [aria-modal="true"]')) return;
    // Escape removes the sheet before Back completes. Pushing now would immediately close Jump.
    if (closingOverlay.current) {
      window.addEventListener('popstate', openJump, { once: true });
      return;
    }
    try {
      history.pushState({ legionJump: true }, '');
    } catch {
      // Some embedded browsers restrict history. The dialog still has a Close button.
    }
    setJumpOpen(true);
  }, [canJump]);
  /** Closes Jump to, then runs `then` once its history entry is gone. */
  function closeJump(then = null) {
    setJumpOpen(false);
    closingOverlay.current = Boolean(history.state?.legionJump);
    leaveOverlay('legionJump', then);
  }

  async function checkMachines() {
    showToast('Checking machines');
    triggerLearnInBackground();
    const startedAt = Date.now();
    const settled = await refreshFleet(nodeInfoRef.current, { forceOffline: true });
    if (settled === undefined) return;
    const all = settled?.machines || [];
    // The machine this app talks to keeps its last state on screen, so only a new answer counts.
    const on = all.filter((m) => m.reachable && m.lastSeenAt >= startedAt).length;
    if (on === 0) showToast('No machine answered.', { tone: 'error' });
    else if (on < all.length) showToast(`${on} of ${all.length} machines answered`);
    else showToast(on === 1 ? `${all[0].name} answered` : `All ${on} machines answered`);
  }

  function runJump(entry) {
    if (entry.run === 'check') {
      screenRefreshRef.current?.();
      checkMachines();
      return;
    }
    const machine = (snapshotRef.current?.machines || []).find((m) => m.name === entry.power?.machine);
    if (machine) requestPower(machine, entry.power.choice);
  }

  function chooseJump(entry) {
    if (!entry.href) {
      if (jumpOpen) closeJump(() => runJump(entry));
      else runJump(entry);
    } else if (entry.href === window.location.hash) {
      closeJump();
    } else if (history.state?.legionJump) {
      // The result takes the overlay's place in history, so Back returns to where it was opened.
      history.replaceState({ legionFromJump: true }, '', entry.href);
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    } else {
      window.location.hash = entry.href;
    }
  }

  const jumpSource = {
    deviceNoun,
    machines,
    tools,
    allowedSet,
    allowedOnMachine,
    whoami: nodeInfo?.whoami || null,
    showOffline: settings.showOffline !== false,
    technical: Boolean(settings.technical),
    canPair: link.kind === 'app',
    canWaitForWifi: link.canWaitForWifi,
  };

  useLayoutEffect(() => {
    function shortcut(e) {
      if (!canJump || e.defaultPrevented || e.repeat || e.isComposing || e.altKey || e.shiftKey ||
          !(e.metaKey || e.ctrlKey) || e.key.toLowerCase() !== 'k') return;
      if (e.target.closest?.('input:not([type="search"]), textarea, select, [contenteditable], [role="dialog"]')) return;
      e.preventDefault();
      openJump();
    }
    window.addEventListener('keydown', shortcut);
    return () => window.removeEventListener('keydown', shortcut);
  }, [canJump, openJump]);

  /** What the screen is called: in its heading, in the title of the window and for who cannot see it. */
  function namePage() {
    if (route.section === 'files') {
      if (route.view === 'folder') {
        return folderDisplayName(filesMeta.resolvedPath || route.path, {
          technical: Boolean(settings.technical),
          homePath: folderChanges.getHome(route.machine),
        });
      }
      if (route.view === 'sync') return syncedFolder?.name || 'Synced folder';
      return { search: 'Search', favourites: 'Favourites', recent: 'Recent' }[route.view] || 'Files';
    }
    if (route.section === 'machines') return route.machine || 'Machines';
    if (route.section === 'activity') return 'Activity';
    if (route.section === 'settings') return settingsPageTitle(route);
    if (route.allTools) return route.tool || 'All tools';
    return route.action ? findActionById(route.action, tools, allowedSet, nodeInfo?.whoami)?.title || 'Action' : 'Jump to';
  }
  const syncedFolder = route.view === 'sync' ? (filesMeta.syncFolders || []).find((f) => f.id === route.syncId) : null;
  const pageName = namePage();
  const windowTitle = !booting && linkState?.ready && !pairingOpen ? `${pageName}, Legion` : 'Legion';
  useLayoutEffect(() => {
    document.title = windowTitle;
  }, [windowTitle]);

  /** The header of a place: its name, one fact when there is one worth saying, search and settings. */
  function rootHeader(fact = null) {
    return html`
      <header class="top" data-tauri-drag-region>
        <h1 data-tauri-drag-region>${pageName}${fact ? html`<small>${fact}</small>` : null}</h1>
        ${wide
          ? null
          : html`
              <span class="top-actions">
                <${JumpButton} onOpen=${openJump} />
                <a class="btn icon" href="#/settings" aria-label="Settings"><${Icon} name="gear" /></a>
              </span>
            `}
      </header>
    `;
  }

  /**
   * The header of a screen inside a place: back, its title, and what belongs beside it. `isName`: the
   * title is a name that someone gave, so where it is cut its end stays, and it is not taken for one of `peers`.
   */
  function subHeader(title, { isName = false, peers = null, fact = null, before = null, after = null, back = goBack, backLabel = 'Back', className = '' } = {}) {
    return html`
      <header class=${`top sub ${className}`.trim()} data-tauri-drag-region>
        <button type="button" class="btn icon back" aria-label=${backLabel} onClick=${back}>
          <${Icon} name="back" />
        </button>
        ${before}
        <h1 aria-label=${isName ? [title, fact?.trim()].filter(Boolean).join(', ') : undefined} data-tauri-drag-region><span data-tauri-drag-region>${isName ? html`<${FileNameSingle} name=${title} peers=${peers} lines=${inFolderTitle && banner ? 1 : 2} data-tauri-drag-region />` : title}</span>${fact ? html`<small>${fact}</small>` : null}</h1>
        ${after}
      </header>
    `;
  }

  function filesHeader() {
    if (filesSelecting) {
      const sum = selectionSummary(filesMeta.entries, filesSelectedPaths);
      const allPicked = filesMeta.entries.length > 0 && sum.count >= filesMeta.entries.length;
      return subHeader(`${sum.count} selected`, {
        fact: sum.allSizesKnown ? formatBytes(sum.totalBytes) : null,
        back: () => filesActions.endSelect(),
        backLabel: 'Stop selecting',
        after: html`
          <button
            type="button"
            class="btn small quiet"
            onClick=${() => filesActions.toggleSelectAll(filesMeta.entries)}
          >
            ${allPicked ? 'Deselect all' : selectAllLabel(filesMeta.entries.length, filesMeta.partial)}
          </button>
        `,
      });
    }
    if (route.view === 'folder') return subHeader(pageName, { isName: true, after: inFolderTitle ? banner : null });
    if (route.view === 'search') {
      const { count, machineCount, more } = filesSearchSummary;
      const where = route.machine
        ? `in ${folderDisplayName(route.path, { homePath: folderChanges.getHome(route.machine) })}`
        : machineCount > 0
          ? `on ${machineCount} ${machineCount === 1 ? 'machine' : 'machines'}`
          : null;
      return subHeader(pageName, { fact: where && count > 0 ? `${count}${more ? '+' : ''} found ${where}` : null });
    }
    if (route.view === 'sync') {
      const members = syncedFolder?.members?.length || 0;
      return subHeader(pageName, {
        isName: true,
        fact: members > 0 ? `Kept in sync on ${members === 1 ? '1 machine' : `${members} machines`}` : null,
      });
    }
    return route.view === 'home' ? rootHeader() : subHeader(pageName);
  }

  function renderHeader() {
    if (isWideSplitHost) return null;
    if (route.section === 'files' || (isPhoneMachineFiles && filesSelecting)) return filesHeader();

    if (inMachinePhone) {
      const m = selectedMachine;
      // What is wrong with a machine that is off is what its page is about.
      const isChecked = !m?.unanswered && (m?.asking || m?.status === 'asking');
      return subHeader(pageName, {
        isName: true,
        peers: machines.map((other) => other.name),
        className: 'with-tabs',
        // The other tabs say that it is asked. They keep the line its state will take.
        fact: cutOff || !(m?.reachable || isChecked) ? null : m.reachable || route.tab === 'overview' ? formatMachineStateLine(m) : '\u00a0',
        before: m || !snapshot ? html`<span class=${machineDot(m)} aria-hidden="true"></span>` : null,
        after: html`
          <${PowerButton} machine=${m} />
          ${m || !snapshot ? html`<${MachineTabs} machineName=${route.machine} tab=${route.tab} />` : null}
        `,
      });
    }

    if (route.section === 'actions') {
      if (route.allTools) {
        const spec = route.tool ? (tools || []).find((t) => t.name === route.tool) : null;
        return subHeader(pageName, {
          after: spec ? html`<span class=${`chip fx ${spec.effect}`}>${spec.effect}</span>` : null,
        });
      }
      return subHeader(pageName);
    }

    if (route.section === 'settings') return subHeader(pageName, { isName: Boolean(route.item) });
    if (route.section === 'activity') return route.jobId ? subHeader(pageName) : rootHeader();
    return rootHeader(cutOff ? null : formatMachinesHeaderSubtitle(machines, { cachedAt: snapshot?.cachedAt ?? null }));
  }

  function renderDock() {
    if (hasFilesDock) {
      return html`
        <${FilesDock}
          route=${filesRoute}
          filesState=${{
            caps: filesMeta.caps,
            machine: filesMeta.machine,
            selecting: filesSelecting,
            selectedPaths: filesSelectedPaths,
            entries: filesMeta.entries,
            resolvedPath: filesMeta.resolvedPath,
            sortPref: filesSortPref,
            kindFilter: filesKindFilter,
            resolvedViewMode: filesResolvedViewMode,
          }}
          filesActions=${filesActions}
          onNavigateHref=${filesActions.pushHref}
        />
      `;
    }
    if (isPhoneCommand && selectedMachine) {
      return html`
        <div class="dock">
          <${CommandComposer}
            machine=${selectedMachine}
            link=${link}
            allowedSet=${commandAccess(allowedOnMachine(selectedMachine.name))}
            runs=${commandRunsByMachine[selectedMachine.name]}
            state=${commandDrafts[selectedMachine.name]}
            onStateChange=${commandRunsApi.setDraft}
            onAppendRun=${commandRunsApi.appendRun}
            onUpdateRun=${commandRunsApi.updateRun}
            onClearRuns=${commandRunsApi.clearRuns}
            onEnsureAwake=${ensureAwakeMachine}
          />
        </div>
      `;
    }
    return null;
  }

  function renderNav() {
    if (!showBottomNav) return null;
    const link = (section, icon, label, className) => html`
      <a
        class=${className}
        href=${routeHref({ section })}
        aria-current=${place === section ? 'page' : undefined}
      >
        <span class="nav-icon"><${Icon} name=${icon} /></span>${label}
      </a>
    `;
    return html`
      <nav class="nav" aria-label="Main" data-tauri-drag-region>
        ${wide
          ? html`
              <button
                type="button"
                aria-label="Jump to"
                aria-haspopup="dialog"
                aria-keyshortcuts="Control+k Meta+k"
                title=${`Jump to (${jumpShortcut()})`}
                disabled=${!canJump}
                onClick=${openJump}
              >
                <span class="nav-icon"><${Icon} name="search" /></span>Jump to
              </button>
            `
          : null}
        ${link('machines', 'machines', 'Machines')}
        ${link('files', 'files', 'Files')}
        ${link('activity', 'activity', 'Activity')}
        ${wide ? link('settings', 'gear', 'Settings', 'last') : null}
      </nav>
    `;
  }

  const openMusicOverlay = useCallback((fromRect = null) => {
    if (!musicController.getState().loaded) return;
    setMusicTransitionFromRect(fromRect || null);
    if (!musicOverlayHistoryRef.current) {
      window.history.pushState({ legionMusicOverlay: true, legionFilesSelect: history.state?.legionFilesSelect }, '');
      musicOverlayHistoryRef.current = true;
    }
    setMusicOverlayOpen(true);
  }, [musicController]);

  const closeMusicOverlay = useCallback(() => {
    setMusicOverlayOpen(false);
    setMusicTransitionFromRect(null);
    if (musicOverlayHistoryRef.current) {
      musicOverlayHistoryRef.current = false;
      leaveEntry();
    }
  }, []);

  const clearMusicTransitionRect = useCallback(() => {
    setMusicTransitionFromRect(null);
  }, []);

  // Close the overlay if playback is dismissed (e.g. 10-minute pause timeout or native stop)
  // or if a route viewer opens over it.
  useEffect(() => {
    if (musicOverlayOpen && (!musicState.loaded || route.viewer)) {
      closeMusicOverlay();
    }
  }, [musicOverlayOpen, musicState.loaded, route.viewer, closeMusicOverlay]);

  // Android notification tap asks the page to open the active song's screen.
  useEffect(() => {
    const onOpenMusic = () => {
      if (musicController.getState().loaded && !routeRef.current?.viewer) {
        openMusicOverlay(null);
      }
    };
    window.addEventListener('legion:open-music-player', onOpenMusic);
    return () => window.removeEventListener('legion:open-music-player', onOpenMusic);
  }, [musicController, openMusicOverlay]);

  // Keep route.viewer in sync when music auto-advances or changes via MediaSession/notification
  // while the song's screen is currently open from a Files route.
  useEffect(() => {
    const prev = prevMusicTrackRef.current;
    const nextMachine = musicState.loaded ? musicState.machine : null;
    const nextPath = musicState.loaded ? musicState.path : null;
    prevMusicTrackRef.current = { machine: nextMachine, path: nextPath };

    if (!nextMachine || !nextPath) return;
    if (prev.machine === nextMachine && prev.path === nextPath) return;
    const cur = routeRef.current;
    if (
      cur?.viewer &&
      prev.machine &&
      prev.path &&
      cur.viewer.machine === prev.machine &&
      cur.viewer.path === prev.path &&
      cur.viewer.machine === nextMachine &&
      cur.viewer.path !== nextPath
    ) {
      const href = routeHref({ ...cur, viewer: { machine: nextMachine, path: nextPath } });
      window.history.replaceState(window.history.state, '', href);
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    }
  }, [musicState.loaded, musicState.machine, musicState.path]);

  const hideToastOnRoute =
    route.section === 'activity' &&
    Boolean(toast?.suppressOnActivity || toast?.actionHref === '#/activity');
  const visibleToast = hideToastOnRoute || (filesSelecting && lastingToastsRef.current.includes(toast) && !toast.late) ? null : toast;
  // Keep the list and its controls stationary. Share the folder title row for
  // confirmations, leaving the full message area available for errors.
  const inFolderTitle = (isFilesFolder || (wide && isFilesRoot && filesMeta.machine)) &&
    !filesSelecting && !route.viewer && !musicOverlayOpen && visibleToast && visibleToast.tone !== 'error' &&
    (!visibleToast.actionLabel || visibleToast.actionHref === '#/activity');
  const transferSummary = inFolderTitle && visibleToast.summary;
  const banner = visibleToast
    ? html`
        <div
          class=${visibleToast.tone === 'error' ? 'toast-banner error'
            : inFolderTitle
              ? 'toast-banner file-note' : 'toast-banner'}
          role=${visibleToast.tone === 'error' ? 'alert' : 'status'}
        >
          <span class=${transferSummary ? 'transfer-detail' : ''} title=${visibleToast.message}>${visibleToast.message}</span>
          ${visibleToast.actionLabel && visibleToast.onAction
            ? html`
                <button
                  type="button"
                  class="btn small primary"
                  onClick=${() => {
                    const fn = visibleToast.onAction;
                    clearToast();
                    fn();
                  }}
                >
                  ${visibleToast.actionLabel}
                </button>
              `
            : visibleToast.actionLabel && visibleToast.actionHref
              ? html`
                  <a
                    class="btn small primary"
                    href=${visibleToast.actionHref}
                    title=${transferSummary ? visibleToast.message : undefined}
                    onClick=${clearToast}
                  >
                    ${transferSummary && html`<b aria-hidden="true">${transferSummary}</b>`}
                    ${visibleToast.actionLabel}
                  </a>
                `
              : null}
          <button
            type="button"
            class="btn small quiet"
            aria-label="Dismiss"
            onClick=${clearToast}
          >
            OK
          </button>
        </div>
      `
    : null;
  const powerMachine = powerFor ? machines.find((m) => m.name === powerFor) || null : null;
  const showMiniPlayer = Boolean(
    linkState?.ready && !booting && !pairingOpen && musicState.loaded && !musicOverlayOpen && !route.viewer,
  );

  const appClasses = [
    'app',
    !showBottomNav ? 'standalone' : '',
    hasDock ? 'docked' : '',
    showMiniPlayer ? 'has-mini' : '',
    isWideSplitHost ? 'split-screen' : '',
  ]
    .filter(Boolean)
    .join(' ');

  const refreshPane = pullDisabled ? null : handlePullRefresh;
  // The same screen in its own place and in the Files tab of a machine.
  const filesView = filesRoute && html`
    <${FilesView}
      folderNote=${inFolderTitle ? banner : null}
      dialogOpen=${Boolean(jumpOpen || confirmRequest || filesSheet)}
      route=${filesRoute}
      inMachine=${route.section === 'machines'}
      shownName=${shownName}
      wide=${wide}
      snapshot=${snapshot}
      link=${link}
      capsStore=${capsStore}
      folderChanges=${folderChanges}
      onRegisterRefresh=${registerScreenRefresh}
      onScreenRefresh=${refreshPane}
      onRegisterPopState=${registerPopStateInterceptor}
      nodeInfo=${nodeInfo}
      tools=${tools}
      allowedSet=${allowedSet}
      settings=${settings}
      deviceNoun=${deviceNoun}
      thumbCache=${thumbCache}
      musicController=${musicController}
      musicState=${musicState}
      filesState=${{
        sortPref: filesSortPref,
        kindFilter: filesKindFilter,
        showHidden: filesShowHidden,
        selecting: filesSelecting,
        selectedPaths: filesSelectedPaths,
        sheet: filesSheet,
        viewModeOverride: filesViewModeOverride,
        resolvedViewMode: filesResolvedViewMode,
      }}
      filesActions=${filesActions}
      wakePendingSet=${wakePendingSet}
      onRefreshFleet=${(opts) => refreshFleet(nodeInfo, opts)}
      onEnsureAwake=${ensureAwakeMachine}
      onRequestConfirm=${openConfirm}
      onToast=${showToast}
    />
  `;

  const manageView = route.section === 'actions' && html`
    <${ManageScreen}
      action=${route.action}
      item=${route.item}
      inMachine=${Boolean(projectsFor)}
      link=${link}
      capsStore=${capsStore}
      snapshot=${snapshot}
      nodeInfo=${nodeInfo}
      tools=${tools}
      allowedSet=${allowedSet}
      technical=${Boolean(settings.technical)}
      onRequestConfirm=${openConfirm}
      onRegisterRefresh=${registerScreenRefresh}
      onRefreshFleet=${() => refreshFleet(nodeInfo)}
      onEnsureAwake=${ensureAwakeMachine}
    />
  `;

  return html`
    <div ref=${shellRef} class=${wide || viewportWidth < 820 ? 'shell' : 'shell narrow'} onClick=${onShellClick}>
      <${IconSprite} />
      ${startupUpdating
        ? html`<div class="startup-update" role="status" aria-live="polite">Updating…</div>`
        : booting && !(snapshot && route.section === 'machines')
        ? html`
            <div class="app standalone">
              <main class="main">
                ${remembered && !showRemembered ? null : html`<div class="empty late" role="status">Connecting</div>`}
              </main>
            </div>
          `
        : (!booting && !linkState?.ready) || pairingOpen
          ? html`
              <${StartView}
                link=${link}
                linkState=${linkState}
                pairingController=${pairingController}
                pairingState=${pairingState}
                onCancel=${linkState?.ready ? () => setPairingOpen(false) : null}
                onConnected=${(next) => {
                  setPairingOpen(false);
                  setFleetError(null);
                  capsStore.invalidate();
                  setPairNotice(
                    next?.last_paired ? { summary: next.last_paired, screen: 'machines' } : null,
                  );
                  hydrate(next);
                }}
              />
            `
          : html`
              <${CutOffContext.Provider} value=${cutOff ? askFleet : null}>
              <div class=${appClasses}>
                ${renderHeader()}
                ${!inFolderTitle && banner}
                <${ScrollContainer}
                  as="main"
                  aria-label=${pageName}
                  containerRef=${mainRef}
                  place=${isWideSplitHost ? null : scrollPlace(route)}
                  className=${isPhoneCommand ? 'main command-stream' : isWideSplitHost ? 'main split-host' : 'main'}
                  onRefresh=${isWideSplitHost ? null : handlePullRefresh}
                  disabled=${pullDisabled || isWideSplitHost}
                  onTouchStart=${onMainTouchStart}
                  onTouchEnd=${onMainTouchEnd}
                  onTouchCancel=${onMainTouchCancel}
                  onPointerDown=${onMainPointerDown}
                  onPointerUp=${onMainPointerUp}
                  onPointerCancel=${onMainPointerCancel}
                >
                  ${place === 'machines'
                    ? html`
                        <${MachinesView}
                          snapshot=${snapshot}
                          error=${cutOff ? null : fleetError}
                          pairNotice=${pairNotice?.screen === 'machines' ? pairNotice.summary : null}
                          onDismissPairNotice=${() => setPairNotice(null)}
                          updateState=${updateState}
                          onOpenWhatIsNew=${() => setWhatIsNewOpen(true)}
                          onDismissUpdateNotice=${handleDismissUpdateNotice}
                          loading=${refreshing}
                          shownName=${shownName}
                          wide=${wide}
                          route=${projectsFor ? { section: 'machines', machine: projectsFor, tab: 'projects' } : route}
                          projects=${projectsFor ? manageView : null}
                          onScreenRefresh=${refreshPane}
                          link=${link}
                          capsStore=${capsStore}
                          onObserveTransferJobs=${observeTransferJobs}
                          transferStartSeq=${transferStartSeq}
                          onRegisterRefresh=${registerScreenRefresh}
                          nodeInfo=${nodeInfo}
                          allowedSet=${allowedSet}
                          allowedOnMachine=${allowedOnMachine}
                          settings=${settings}
                          files=${filesView}
                          wakePendingSet=${wakePendingSet}
                          onEnsureAwake=${ensureAwakeMachine}
                          onRefresh=${askFleet}
                          onUpdateMachineSys=${handleUpdateMachineSys}
                          commandRuns=${{ byMachine: commandRunsByMachine, drafts: commandDrafts }}
                          onCommandRunsChange=${commandRunsApi}
                        />
                      `
                    : route.section === 'files'
                      ? filesView
                      : route.section === 'activity'
                        ? html`
                            <${ActivityView}
                              route=${route}
                              snapshot=${snapshot}
                              link=${link}
                              nodeInfo=${nodeInfo}
                              allowedOnMachine=${allowedOnMachine}
                              settings=${settings}
                              wide=${wide}
                              deviceNoun=${deviceNoun}
                              deviceTransfers=${deviceTransfers}
                              onObserveTransferJobs=${observeTransferJobs}
                              transferStartSeq=${transferStartSeq}
                              onRegisterRefresh=${registerScreenRefresh}
                              onScreenRefresh=${refreshPane}
                              onOpenTransfer=${handleOpenDeviceTransfer}
                              onShowTransferInFolder=${
                                typeof link?.showTransferInFolder === 'function'
                                  ? handleShowDeviceTransferInFolder
                                  : null
                              }
                              onRefreshFleet=${() => refreshFleet(nodeInfo)}
                            />
                          `
                        : route.section === 'actions' && hasManageScreen(findActionById(route.action, tools, allowedSet), snapshot?.machines)
                          ? manageView
                        : route.section === 'actions'
                          ? html`
                              <${ActionsView}
                                route=${route}
                                tools=${tools}
                                allowedSet=${allowedSet}
                                capsStore=${capsStore}
                                allowedOnMachine=${allowedOnMachine}
                                nodeInfo=${nodeInfo}
                                snapshot=${snapshot}
                                link=${link}
                                folderChanges=${folderChanges}
                                settings=${settings}
                                wide=${wide}
                                jumpSource=${jumpSource}
                                onJump=${chooseJump}
                                onPower=${requestPower}
                                onEnsureAwake=${ensureAwakeMachine}
                                onRequestConfirm=${openConfirm}
                              />
                            `
                          : html`
                              <${SettingsView}
                                route=${route}
                                wide=${wide}
                                deviceNoun=${deviceNoun}
                                link=${link}
                                capsStore=${capsStore}
                                onRegisterRefresh=${registerScreenRefresh}
                                onScreenRefresh=${refreshPane}
                                linkState=${linkState}
                                pairingController=${pairingController}
                                pairingState=${pairingState}
                                nodeInfo=${nodeInfo}
                                tools=${tools}
                                allowedSet=${allowedSet}
                                snapshot=${snapshot}
                                onRefreshFleet=${() => refreshFleet(nodeInfo)}
                                onEnsureAwake=${ensureAwakeMachine}
                                settings=${settings}
                                pairNotice=${pairNotice?.screen === 'connections' ? pairNotice.summary : null}
                                onDismissPairNotice=${() => setPairNotice(null)}
                                updateState=${updateState}
                                onCheckUpdates=${handleCheckUpdates}
                                onInstallUpdate=${handleInstallUpdate}
                                onSetAutoUpdate=${handleSetAutoUpdate}
                                onDismissUpdateNotice=${handleDismissUpdateNotice}
                                onUpdateSettings=${updateSettings}
                                onRequestConfirm=${openConfirm}
                                onAcceptIdentityChange=${handleAcceptIdentityChange}
                                onDismissIdentityChange=${handleDismissIdentityChange}
                                onConnected=${(next) => {
                                  setFleetError(null);
                                  capsStore.invalidate();
                                  folderChanges.clearCache();
                                  setPairNotice(
                                    next?.last_paired
                                      ? { summary: next.last_paired, screen: 'connections' }
                                      : null,
                                  );
                                  hydrate(next);
                                }}
                                onSelectNode=${
                                  link.kind === 'app' && typeof link.selectNode === 'function'
                                    ? async (node) => {
                                        // What is on the screen stays until the switch worked.
                                        const next = await link.selectNode(node);
                                        if (refreshAbortRef.current) {
                                          refreshAbortRef.current.abort();
                                          refreshAbortRef.current = null;
                                        }
                                        refreshInFlightRef.current = false;
                                        sessionCache.clear();
                                        persistentCache.clear();
                                        capsStore.invalidate();
                                        folderChanges.clearCache();
                                        musicController.dismiss();
                                        setSnapshot(null);
                                        await hydrate(next);
                                      }
                                    : null
                                }
                                onDisconnected=${async () => {
                                  const st = await link.state();
                                  if (refreshAbortRef.current) {
                                    refreshAbortRef.current.abort();
                                    refreshAbortRef.current = null;
                                  }
                                  refreshInFlightRef.current = false;
                                  sessionCache.clear();
                                  persistentCache.clear();
                                  capsStore.invalidate();
                                  folderChanges.clearCache();
                                  setSnapshot(null);
                                  await hydrate(st);
                                }}
                              />
                            `}
                <//>
                ${cutOff ? html`<${CutOff} bar=${true} />` : null}
                ${renderDock()}
                ${showMiniPlayer
                  ? html`
                      <${MiniPlayer}
                        musicState=${musicState}
                        musicController=${musicController}
                        onOpenScreen=${openMusicOverlay}
                      />
                    `
                  : null}
                ${renderNav()}
                ${jumpOpen &&
                html`<${JumpDialog} source=${jumpSource} onChoose=${chooseJump} onClose=${() => closeJump()} />`}
                ${powerMachine &&
                html`
                  <${PowerMenu}
                    key=${powerMachine.name}
                    machine=${powerMachine}
                    link=${link}
                    allowedSet=${powerMachine.reachable ? allowedOnMachine(powerMachine.name) : allowedSet}
                    whoami=${(powerMachine.thisNode && nodeInfo?.whoami) || null}
                    technical=${Boolean(settings.technical)}
                    wakePending=${wakePendingSet.has(powerMachine.name)}
                    onChoose=${requestPower}
                    onCancelPending=${cancelPower}
                    onClose=${() => setPowerFor(null)}
                  />
                `}
              </div>
              <//>
            `}
      ${!musicState.usingNative
        ? html`
            <audio
              class="app-audio-host"
              data-legion-music-audio="true"
              ref=${musicController.bindAudioElement}
              preload="metadata"
              aria-hidden="true"
              onLoadedMetadata=${musicController.audioHandlers.onLoadedMetadata}
              onPlay=${musicController.audioHandlers.onPlay}
              onPlaying=${musicController.audioHandlers.onPlaying}
              onPause=${musicController.audioHandlers.onPause}
              onWaiting=${musicController.audioHandlers.onWaiting}
              onCanPlay=${musicController.audioHandlers.onCanPlay}
              onSeeked=${musicController.audioHandlers.onSeeked}
              onTimeUpdate=${musicController.audioHandlers.onTimeUpdate}
              onProgress=${musicController.audioHandlers.onProgress}
              onEnded=${musicController.audioHandlers.onEnded}
              onError=${musicController.audioHandlers.onError}
            />
          `
        : null}
      ${musicOverlayOpen && musicState.loaded && !route.viewer
        ? html`
            <${FilesViewer}
              machine=${musicState.machine}
              path=${musicState.path}
              entry=${musicState.entry}
              siblings=${musicState.siblings}
              link=${link}
              caps=${capsStore.fileCapabilities(musicState.machine, { fallbackAllowedSet: allowedSet })}
              capsStore=${capsStore}
              musicController=${musicController}
              musicState=${musicState}
              transitionFromRect=${musicTransitionFromRect}
              onConsumeTransitionRect=${clearMusicTransitionRect}
              onRegisterPopState=${registerPopStateInterceptor}
              deviceNoun=${deviceNoun}
              technical=${Boolean(settings.technical)}
              onClose=${closeMusicOverlay}
              onOpenExternally=${
                typeof link?.openExternally === 'function'
                  ? (item) =>
                      link.openExternally({
                        machine: musicState.machine,
                        path: item.path,
                        name: item.name,
                        size: item.size,
                        mime: item.mime,
                      })
                  : null
              }
            />
          `
        : null}
      ${whatIsNewOpen && updateState?.just_updated
        ? html`
            <${Sheet}
              title=${`What is new in ${updateState.just_updated.version}`}
              onClose=${() => setWhatIsNewOpen(false)}
            >
              <p>${updateState.just_updated.notes}</p>
              ${settings.technical
                ? html`
                    <div class="list spaced">
                      <dl class="kv">
                        <dt>channel</dt>
                        <dd>${updateState.just_updated.channel}</dd>
                        <dt>build</dt>
                        <dd>${updateState.just_updated.build}</dd>
                        <dt>sequence</dt>
                        <dd>${updateState.just_updated.sequence}</dd>
                      </dl>
                    </div>
                  `
                : null}
              <div class="actions">
                <button type="button" class="btn primary full" onClick=${handleDismissUpdateNotice}>
                  Done
                </button>
              </div>
            <//>
          `
        : null}
      ${confirmRequest
        ? html`
            <${ConfirmSheet}
              request=${confirmRequest}
              technical=${Boolean(settings.technical)}
              onClose=${(then) => { if (confirmRequestRef.current === confirmRequest) closeConfirm(then); }}
              onLeft=${() => confirmRequest.onLeft && afterOverlay(confirmRequest.onLeft)}
            />
          `
        : null}
      <${ShareFlow}
        link=${link}
        machines=${!booting && !linkState?.ready ? [] : snapshot?.machines}
        capsStore=${capsStore}
        wakeController=${wakeController}
        technical=${Boolean(settings.technical)}
        deviceNoun=${deviceNoun}
      />
      ${wakeUiState?.sheet
        ? html`
            <${WakeSheet}
              key=${wakeUiState.sheet.machineName}
              sheet=${wakeUiState.sheet}
              onConfirm=${() => wakeController.confirmWake(wakeUiState.sheet.machineName)}
              onRetry=${() => wakeController.retry(wakeUiState.sheet.machineName)}
              onStop=${() => wakeController.stop(wakeUiState.sheet.machineName)}
              onDismiss=${() => wakeController.dismiss(wakeUiState.sheet.machineName)}
            />
          `
        : null}
    </div>
  `;
}

render(html`<${App} />`, document.getElementById('root'));
