// Sheets for Files: Send to (with destination folder picker), Sort, Folder More, New folder,
// Rename, Search More filters, and Sync folder actions.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import {
  baseFileName,
  buildTransferDestination,
  folderDisplayName,
  formatPathForDisplay,
  joinFilePath,
  parentFilePath,
  plainCategoryLabel,
  revealLabel,
  sortDescription,
} from '../lib/files.js';
import {
  readRecentDestinations,
  recordRecentDestination,
  removePathFromRecentDestinations,
} from '../lib/files-store.js';
import { isFileNotFoundError } from '../lib/path-change.js';
import { sendWithinMachine } from '../lib/files-local.js';
import { formatBytes, formatRelativeTime, primaryDisk } from '../lib/format.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import { useMenu } from './files-menu.js';
import { Notice, Sheet } from './common.js';
import { FileName, FileNameList, FileNameSingle } from './file-name.js';

function safeStorage() {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** One action in a menu: what it does in words, with a mark to find it by. */
function SheetAction({ icon, label, fact = null, danger = false, onClick, shortcuts }) {
  return html`
    <button type="button" class=${danger ? 'row sheet-action danger' : 'row sheet-action'}
      aria-keyshortcuts=${shortcuts} onClick=${onClick}>
      <span class="place-icon" aria-hidden="true"><${Icon} name=${icon} /></span>
      <span class="body"><span class="title">${label}</span></span>
      ${fact ? html`<span class="row-fact">${fact}</span>` : null}
    </button>
  `;
}

/** Copies, and says so in place: the sheet stays, so the name can still be read. */
function CopyAction({ text, label }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return undefined;
    const timer = window.setTimeout(() => setCopied(false), 1400);
    return () => window.clearTimeout(timer);
  }, [copied]);
  return html`
    <${SheetAction}
      icon=${copied ? 'check' : 'copy'}
      label=${copied ? 'Copied' : label}
      onClick=${() => navigator.clipboard?.writeText(text).then(() => setCopied(true), () => {})}
    />
  `;
}

function freeDiskPhrase(machine) {
  const disk = primaryDisk(machine?.sys?.disks);
  if (!disk?.disk?.available) return '';
  return `${formatBytes(disk.disk.available)} free`;
}

// ── Send to sheet ────────────────────────────────────────────────────────────────────────────

export function SendToSheet({
  sourceMachine,
  items = [],
  machines = [],
  favourites = [],
  caps,
  capsStore = null,
  folderChanges = null,
  allowedSet,
  wakePendingSet = null,
  deviceNoun = 'phone',
  technical = false,
  link,
  onEnsureAwake,
  onRefreshFleet,
  onLocalDone,
  onStarted,
  onClose,
  initialDest = null,
  initialDir = null,
}) {
  const [mode, setMode] = useState('copy'); // 'copy' | 'move'
  const [, setCapsRev] = useState(0);
  const canWake = allowedSet ? allowedSet.has('power.wake') : false;

  useEffect(() => {
    if (!capsStore) return undefined;
    const unsub = capsStore.subscribe(() => setCapsRev((n) => n + 1));
    if (sourceMachine) capsStore.ensure(sourceMachine).catch(() => {});
    return unsub;
  }, [capsStore, sourceMachine]);

  const sourceCaps = useMemo(
    () => (capsStore && sourceMachine ? capsStore.fileCapabilities(sourceMachine, { fallbackAllowedSet: allowedSet }) : caps),
    [capsStore, sourceMachine, allowedSet, caps, capsStore ? capsStore.getRevision() : 0],
  );

  // Order machines: online other machines first, then off machines, then source machine last.
  const orderedMachines = useMemo(() => {
    const onlineOthers = machines.filter((m) => m.reachable && m.name !== sourceMachine);
    const offline = machines.filter((m) => !m.reachable);
    const sourceOnline = machines.filter((m) => m.reachable && m.name === sourceMachine);
    return [...onlineOthers, ...offline, ...sourceOnline];
  }, [machines, sourceMachine]);

  const defaultDest = useMemo(() => {
    const firstOnlineOther = orderedMachines.find((m) => m.reachable && m.name !== sourceMachine);
    if (firstOnlineOther) return firstOnlineOther.name;
    const firstOnline = orderedMachines.find((m) => m.reachable);
    if (firstOnline) return firstOnline.name;
    if (caps?.hasDownload) return '__device__';
    return '';
  }, [orderedMachines, sourceMachine, caps?.hasDownload]);

  const [dest, setDest] = useState(initialDest || defaultDest);
  const [destDirByMachine, setDestDirByMachine] = useState(() => (initialDest && initialDir ? { [initialDest]: initialDir } : {}));
  const [pickingFolder, setPickingFolder] = useState(false);
  const [browsePath, setBrowsePath] = useState('~');
  const [browseDirs, setBrowseDirs] = useState([]);
  const [browseLoading, setBrowseLoading] = useState(false);
  const [browseError, setBrowseError] = useState(null);

  const isSameMachine = dest === sourceMachine;
  const canMove = isSameMachine
    ? Boolean(sourceCaps?.hasMove || sourceCaps?.hasTransferMove)
    : Boolean(sourceCaps?.hasTransferMove);

  useEffect(() => {
    if (!canMove && mode === 'move') setMode('copy');
  }, [canMove, mode]);

  // While any offline machine shown in this sheet is waking, poll fleet status so it becomes
  // selectable in place as soon as it answers.
  const hasWakingOffMachine = useMemo(
    () => Boolean(wakePendingSet && machines.some((m) => !m.reachable && wakePendingSet.has(m.name))),
    [machines, wakePendingSet],
  );

  useEffect(() => {
    if (!hasWakingOffMachine || typeof onRefreshFleet !== 'function') return undefined;
    let timer = null;
    const stopTimer = () => {
      if (timer !== null) {
        window.clearInterval(timer);
        timer = null;
      }
    };
    const startTimer = () => {
      if (timer === null && isForegroundVisible(link)) {
        timer = window.setInterval(() => {
          if (!isForegroundVisible(link)) {
            stopTimer();
            return;
          }
          onRefreshFleet({ background: true, forceOffline: true });
        }, 600);
      }
    };
    startTimer();
    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (!visible) {
        stopTimer();
      } else {
        startTimer();
        onRefreshFleet({ background: true, forceOffline: true });
      }
    });
    return () => {
      unsubVis();
      stopTimer();
    };
  }, [hasWakingOffMachine, onRefreshFleet, link]);

  const [recentDirsRev, setRecentDirsRev] = useState(0);

  const pinnedDirsForDest = useMemo(() => {
    if (!dest || dest === '__device__') return [];
    return (favourites || []).filter(
      (f) => f.machine === dest && f.kind === 'dir' && f.pinned && f.exists !== false,
    );
  }, [favourites, dest]);

  const recentDirsForDest = useMemo(() => {
    if (!dest || dest === '__device__') return [];
    return readRecentDestinations(safeStorage(), dest);
  }, [dest, recentDirsRev]);

  // Drop recent Send-to destinations that no longer exist on a reachable destination machine.
  useEffect(() => {
    if (!dest || dest === '__device__' || recentDirsForDest.length === 0) return undefined;
    const destMachineObj = machines.find((m) => m.name === dest);
    if (destMachineObj && !destMachineObj.reachable) return undefined;
    let alive = true;
    const toCheck = recentDirsForDest.slice(0, 8);
    (async () => {
      let dropped = false;
      for (const dirPath of toCheck) {
        if (!alive) return;
        try {
          if (capsStore) {
            await capsStore.call('fs.stat', { path: dirPath }, { on: dest });
          } else {
            await link.call('fs.stat', { path: dirPath }, { on: dest });
          }
        } catch (err) {
          if (!alive) return;
          if (isFileNotFoundError(err)) {
            if (removePathFromRecentDestinations(safeStorage(), dest, dirPath, false)) {
              dropped = true;
            }
          }
        }
      }
      if (alive && dropped) {
        setRecentDirsRev((n) => n + 1);
      }
    })();
    return () => {
      alive = false;
    };
  }, [dest, machines, capsStore, link, recentDirsForDest.join('\0')]);

  const chosenDir = useMemo(() => {
    if (!dest || dest === '__device__') return '';
    if (destDirByMachine[dest]) return destDirByMachine[dest];
    if (pinnedDirsForDest.length > 0) return pinnedDirsForDest[0].path;
    if (recentDirsForDest.length > 0) return recentDirsForDest[0];
    return '/home/me';
  }, [dest, destDirByMachine, pinnedDirsForDest, recentDirsForDest]);

  const chosenDirMeta = useMemo(() => {
    const pinned = pinnedDirsForDest.find((p) => p.path === chosenDir);
    if (pinned) {
      return {
        label: pinned.label || folderDisplayName(chosenDir, { technical }),
        sub: formatPathForDisplay((!technical && parentFilePath(chosenDir)) || chosenDir, { technical }),
      };
    }
    return {
      label: folderDisplayName(chosenDir, { technical }),
      sub: formatPathForDisplay((!technical && parentFilePath(chosenDir)) || chosenDir, { technical }),
    };
  }, [chosenDir, pinnedDirsForDest, recentDirsForDest, technical]);

  useEffect(() => {
    if (!pickingFolder || !dest || dest === '__device__') return;
    let alive = true;
    setBrowseLoading(true);
    setBrowseError(null);
    const listCall = capsStore
      ? capsStore.call('fs.list', { path: browsePath, depth: 1, hidden: false }, { on: dest }).then((r) => r.value)
      : link.call('fs.list', { path: browsePath, depth: 1, hidden: false }, { on: dest });
    listCall
      .then((res) => {
        if (!alive) return;
        const resolved = res?.path || browsePath;
        if (resolved !== browsePath) setBrowsePath(resolved);
        setBrowseDirs((res?.entries || []).filter((e) => e.kind === 'dir'));
        setBrowseLoading(false);
      })
      .catch((err) => {
        if (!alive) return;
        setBrowseError(err);
        setBrowseLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [pickingFolder, dest, browsePath, capsStore]);

  const allSizesKnown =
    items.length > 0 && items.every((it) => it && it.kind !== 'dir' && Number.isFinite(it.size));
  const totalBytes = allSizesKnown ? items.reduce((sum, it) => sum + it.size, 0) : 0;
  const what =
    items.length === 1
      ? items[0].name || baseFileName(items[0].path)
      : `${items.length} items`;
  const title = `Send ${what}`;

  const isDeviceDest = dest === '__device__';
  const effectiveMode = !isDeviceDest && canMove ? mode : 'copy';
  const confirmLabel = isDeviceDest
    ? `Download to this ${deviceNoun}`
    : dest === sourceMachine
      ? `${effectiveMode === 'move' ? 'Move' : 'Copy'} here`
      : `${effectiveMode === 'move' ? 'Move' : 'Copy'} to ${dest}`;

  function handleConfirm() {
    if (!dest || items.length === 0) return;
    // Close sheet immediately so nothing blocks the user.
    const destMachine = dest;
    const targetDir = chosenDir;
    const isMove = effectiveMode === 'move';
    if (!onStarted) onClose();

    if (destMachine === '__device__') {
      const downloadable = items.filter((item) => item.kind !== 'dir');
      const startedNames = downloadable.map((item) => item.name || baseFileName(item.path));
      const transferIdsPromise =
        typeof link?.download === 'function'
          ? Promise.all(
              downloadable.map((item) =>
                link
                  .download({
                    machine: sourceMachine,
                    path: item.path,
                    name: item.name || baseFileName(item.path),
                    size: item.size,
                    mime: item.mime,
                  })
                  .catch(() => null),
              ),
            ).then((results) => results.map((r) => r?.id).filter(Boolean))
          : Promise.resolve([]);
      if (onStarted) {
        onStarted({
          kind: 'download',
          summary: 'Downloading',
          transferIdsPromise,
          message:
            startedNames.length === 1
              ? `Downloading ${startedNames[0]}.`
              : `Downloading ${startedNames.length} items.`,
        });
      }
      return;
    }

    recordRecentDestination(safeStorage(), destMachine, targetDir);

    // Same-machine Move uses `fs.move` and same-machine Copy uses `fs.copy` — instant, no job.
    if (destMachine === sourceMachine && ((isMove && sourceCaps?.hasMove) || (!isMove && sourceCaps?.hasCopy))) {
      // Only once the machine has answered does a toast say what happened.
      sendWithinMachine({
        machine: sourceMachine, items, targetDir, isMove, link, capsStore, folderChanges, technical, deviceNoun,
      }).then((result) => onLocalDone?.(result));
      if (onStarted) onStarted({ kind: isMove ? 'move' : 'copy', local: true });
      return;
    }

    const runTransfers = async () => {
      const startedJobs = [];
      for (const item of items) {
        const destPath = buildTransferDestination(targetDir, item.path);
        const srcDir = parentFilePath(item.path) || '~';
        const baseArgs = {
          from: item.path,
          to: `${destMachine}:${destPath}`,
          background: true,
          if_exists: 'rename',
        };
        if (isMove) baseArgs.move = true;

        const callTransfer = (targetMachine, transferArgs) => {
          if (capsStore) {
            return capsStore
              .call('fs.transfer', transferArgs, {
                on: targetMachine,
                optional: isMove ? ['background', 'if_exists'] : ['background', 'if_exists', 'move'],
              })
              .then((r) => r.value);
          }
          const pruned = { from: transferArgs.from, to: transferArgs.to };
          if (sourceCaps?.hasTransferBg) pruned.background = true;
          if (sourceCaps?.hasTransferIfExists) pruned.if_exists = 'rename';
          if (isMove && sourceCaps?.hasTransferMove) pruned.move = true;
          return link.call('fs.transfer', pruned, { on: targetMachine });
        };

        let res = null;
        try {
          res = await callTransfer(sourceMachine, baseArgs);
        } catch {
          // Fall back to starting the transfer on the destination when the source cannot reach it.
          const fallbackArgs = {
            ...baseArgs,
            from: `${sourceMachine}:${item.path}`,
            to: destPath,
          };
          res = await callTransfer(destMachine, fallbackArgs).catch(() => null);
        }
        if (res?.job?.id) {
          startedJobs.push({
            id: res.job.id,
            machine: res.job.machine || sourceMachine,
            label: item.name || baseFileName(item.path),
            move: isMove,
            destMachine,
            destDir: targetDir,
            srcMachine: sourceMachine,
            srcDir,
          });
        } else if (res && folderChanges) {
          // Synchronous transfer (older machine without background jobs).
          folderChanges.changed(destMachine, targetDir, {
            throttle: false,
            reason: 'transfer',
          });
          if (isMove) {
            folderChanges.changed(sourceMachine, srcDir, {
              throttle: false,
              reason: 'transfer',
            });
          }
        }
      }
      return startedJobs;
    };
    const transferJobsPromise = runTransfers();

    const verb = isMove ? 'Moving' : 'Copying';
    if (onStarted) {
      onStarted({
        kind: 'transfer',
        transferJobsPromise,
        summary: `${verb} to ${destMachine}`,
        message: `${verb} ${what} to ${destMachine}.`,
      });
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title=${title} onClose=${onClose}>
      <p class="sheet-sub">${allSizesKnown ? `${formatBytes(totalBytes)} from ${sourceMachine}` : `From ${sourceMachine}`}</p>

      ${!isDeviceDest && canMove
        ? html`
            <div class="seg" role="group" aria-label="Copy or move">
              <button
                type="button"
                aria-pressed=${effectiveMode === 'copy' ? 'true' : 'false'}
                onClick=${() => setMode('copy')}
              >
                Copy
              </button>
              <button
                type="button"
                aria-pressed=${effectiveMode === 'move' ? 'true' : 'false'}
                onClick=${() => setMode('move')}
              >
                Move
              </button>
            </div>
          `
        : null}

      ${pickingFolder && dest && !isDeviceDest
        ? html`
            <p class="label">Choose folder on ${dest}</p>
            ${pinnedDirsForDest.length > 0
              ? html`
                  <${FileNameList} className="list" lines=${2}>
                    ${pinnedDirsForDest.map((p, idx) => {
                      const label = p.label || baseFileName(p.path);
                      const prev = idx > 0 ? pinnedDirsForDest[idx - 1].label || baseFileName(pinnedDirsForDest[idx - 1].path) : null;
                      const next =
                        idx + 1 < pinnedDirsForDest.length
                          ? pinnedDirsForDest[idx + 1].label || baseFileName(pinnedDirsForDest[idx + 1].path)
                          : null;
                      return html`
                        <button
                          key=${p.id}
                          type="button"
                          class=${chosenDir === p.path ? 'row picked' : 'row'}
                          aria-label=${label}
                          title=${label}
                          onClick=${() => {
                            setDestDirByMachine((prevMap) => ({ ...prevMap, [dest]: p.path }));
                            setPickingFolder(false);
                          }}
                        >
                          <span class="thumb folder"><${Icon} name="files" /></span>
                          <span class="body">
                            <${FileName} className="title fn-title" name=${label} before=${prev} after=${next} lines=${2} />
                            <span class="sub">${formatPathForDisplay(technical ? p.path : parentFilePath(p.path) || p.path, { technical })}</span>
                          </span>
                          <span class="check" aria-hidden="true"></span>
                        </button>
                      `;
                    })}
                  <//>
                `
              : null}

            ${recentDirsForDest.length > 0
              ? html`
                  <p class="label">Last used on ${dest}</p>
                  <${FileNameList} className="list" lines=${2}>
                    ${recentDirsForDest.map((dir, idx) => {
                      const label = folderDisplayName(dir, { technical });
                      const prev = idx > 0 ? folderDisplayName(recentDirsForDest[idx - 1], { technical }) : null;
                      const next =
                        idx + 1 < recentDirsForDest.length
                          ? folderDisplayName(recentDirsForDest[idx + 1], { technical })
                          : null;
                      return html`
                        <button
                          key=${dir}
                          type="button"
                          class=${chosenDir === dir ? 'row picked' : 'row'}
                          aria-label=${label}
                          title=${label}
                          onClick=${() => {
                            setDestDirByMachine((prevMap) => ({ ...prevMap, [dest]: dir }));
                            setPickingFolder(false);
                          }}
                        >
                          <span class="thumb folder"><${Icon} name="files" /></span>
                          <span class="body">
                            <${FileName} className="title fn-title" name=${label} before=${prev} after=${next} lines=${2} />
                            <span class="sub">${formatPathForDisplay(technical ? dir : parentFilePath(dir) || dir, { technical })}</span>
                          </span>
                          <span class="check" aria-hidden="true"></span>
                        </button>
                      `;
                    })}
                  <//>
                `
              : null}

            <p class="label">Browse ${formatPathForDisplay(browsePath, { technical })}</p>
            ${browseError ? html`<${Notice} error=${browseError} />` : null}
            <${FileNameList} className="list" lines=${2}>
              ${parentFilePath(browsePath)
                ? html`
                    <button
                      type="button"
                      class="row"
                      onClick=${() => setBrowsePath(parentFilePath(browsePath))}
                    >
                      <span class="place-icon" aria-hidden="true"><${Icon} name="up" /></span>
                      <span class="body"><span class="title">Up a folder</span></span>
                    </button>
                  `
                : null}
              ${browseLoading
                ? html`<p class="sheet-note late">Loading folders…</p>`
                : browseDirs.length === 0
                  ? html`<p class="sheet-note">No folders in here.</p>`
                  : browseDirs.map(
                      (d, idx) => html`
                        <button
                          key=${d.path}
                          type="button"
                          class="row"
                          aria-label=${d.name}
                          title=${d.name}
                          onClick=${() => setBrowsePath(d.path)}
                        >
                          <span class="thumb folder"><${Icon} name="files" /></span>
                          <span class="body">
                            <${FileName}
                              className="title fn-title"
                              name=${d.name}
                              before=${idx > 0 ? browseDirs[idx - 1].name : null}
                              after=${idx + 1 < browseDirs.length ? browseDirs[idx + 1].name : null}
                              lines=${2}
                            />
                          </span>
                          <span class="chev" aria-hidden="true">›</span>
                        </button>
                      `,
                    )}
            <//>
            <div class="actions">
              <button type="button" class="btn" onClick=${() => setPickingFolder(false)}>Back</button>
              <button
                type="button"
                class="btn primary"
                onClick=${() => {
                  setDestDirByMachine((prev) => ({ ...prev, [dest]: browsePath }));
                  setPickingFolder(false);
                }}
              >
                Use ${folderDisplayName(browsePath, { technical })}
              </button>
            </div>
          `
        : html`
            <p class="label">To</p>
            <div class="list" role="radiogroup" aria-label="Destination">
              ${orderedMachines.map((m) => {
                if (!m.reachable) {
                  const waking = Boolean(wakePendingSet?.has(m.name));
                  return html`
                    <div key=${m.name} class="row off">
                      <span class="dot off" aria-hidden="true"></span>
                      <span class="body">
                        <span class="title">${m.name}</span>
                        <span class="sub">${waking ? 'Waking…' : 'Off'}</span>
                      </span>
                      ${m.canWake && canWake && onEnsureAwake
                        ? html`
                            <button
                              type="button"
                              class="btn small"
                              disabled=${waking}
                              onClick=${() =>
                                onEnsureAwake(m, {
                                  kind: 'transfer',
                                  label: `send ${what} to ${m.name}`,
                                  forgettable: true,
                                  onContinue: () => {
                                    setDest(m.name);
                                  },
                                })}
                            >
                              ${waking ? 'Waking…' : 'Wake'}
                            </button>
                          `
                        : null}
                    </div>
                  `;
                }
                const picked = dest === m.name;
                const isSelf = m.name === sourceMachine;
                const sub = isSelf
                  ? 'Another folder on this machine'
                  : m.isLocalComputer && m.name !== 'This computer'
                    ? 'This computer'
                    : '';
                return html`
                  <button
                    key=${m.name}
                    type="button"
                    role="radio"
                    aria-checked=${picked ? 'true' : 'false'}
                    class=${picked ? 'row picked' : 'row'}
                    onClick=${() => setDest(m.name)}
                  >
                    <span class="dot" aria-hidden="true"></span>
                    <span class="body">
                      <span class="title">${m.name}</span>
                      ${sub ? html`<span class="sub">${sub}</span>` : null}
                    </span>
                    <span class="row-fact">${freeDiskPhrase(m)}</span>
                    <span class="check" aria-hidden="true"></span>
                  </button>
                `;
              })}
              ${caps?.hasDownload && effectiveMode !== 'move'
                ? html`
                    <button
                      type="button"
                      role="radio"
                      aria-checked=${isDeviceDest ? 'true' : 'false'}
                      class=${isDeviceDest ? 'row picked' : 'row'}
                      onClick=${() => setDest('__device__')}
                    >
                      <span class="place-icon" aria-hidden="true"><${Icon} name="download" /></span>
                      <span class="body"><span class="title">This ${deviceNoun}</span></span>
                      <span class="check" aria-hidden="true"></span>
                    </button>
                  `
                : null}
            </div>

            ${dest && !isDeviceDest
              ? html`
                  <p class="label">Folder on ${dest}</p>
                  <div class="list">
                    <button
                      type="button"
                      class="row"
                      onClick=${() => {
                        setBrowsePath(chosenDir || '~');
                        setPickingFolder(true);
                      }}
                    >
                      <span class="thumb folder"><${Icon} name="files" /></span>
                      <span class="body">
                        <${FileNameSingle} className="title fn-title" name=${chosenDirMeta.label} lines=${2} />
                        <span class="sub">${chosenDirMeta.sub}</span>
                      </span>
                      <span class="chev word">Change</span>
                    </button>
                  </div>
                `
              : null}

            <div class="sheet-cta">
              <button
                type="button"
                class="btn primary"
                disabled=${!dest}
                onClick=${handleConfirm}
              >
                ${confirmLabel}
              </button>
            </div>
          `}
    <//>
  `;
}

// ── Sort sheet ───────────────────────────────────────────────────────────────────────────────

export function SortSheet({ sortPref, kindFilter = '', onChange, onChangeKind = null, onClose }) {
  const options = [
    { sort: 'name', order: 'asc', label: 'Name, A to Z' },
    { sort: 'name', order: 'desc', label: 'Name, Z to A' },
    { sort: 'modified', order: 'desc', label: 'Newest first' },
    { sort: 'modified', order: 'asc', label: 'Oldest first' },
    { sort: 'size', order: 'desc', label: 'Largest first' },
    { sort: 'size', order: 'asc', label: 'Smallest first' },
  ];
  const kindOptions = [
    { id: '', label: 'Everything' },
    { id: 'image', label: 'Pictures' },
    { id: 'video', label: 'Videos' },
    { id: 'audio', label: 'Music' },
    { id: 'document', label: 'Documents' },
    { id: 'text', label: 'Text' },
    { id: 'archive', label: 'Archives' },
  ];

  return html`
    <${Sheet} entry=${false} className="files-sheet" title=${onChangeKind ? 'Sort and filter' : 'Sort'} onClose=${onClose}>
      <div class="list" role="radiogroup" aria-label="Sort order">
        ${options.map((opt) => {
          const picked = sortPref.sort === opt.sort && sortPref.order === opt.order;
          return html`
            <button
              key=${`${opt.sort}-${opt.order}`}
              type="button"
              role="radio"
              aria-checked=${picked ? 'true' : 'false'}
              class=${picked ? 'row picked' : 'row'}
              onClick=${() => {
                onChange({ sort: opt.sort, order: opt.order });
                onClose();
              }}
            >
              <span class="body"><span class="title">${opt.label}</span></span>
              <span class="check" aria-hidden="true"></span>
            </button>
          `;
        })}
      </div>
      ${onChangeKind
        ? html`
            <p class="label">Show</p>
            <div class="chips file-chips" role="group" aria-label="Filter by kind">
              ${kindOptions.map(
                (opt) => html`
                  <button
                    key=${opt.id || 'all'}
                    type="button"
                    class="chip-btn"
                    aria-pressed=${(kindFilter || '') === opt.id ? 'true' : 'false'}
                    onClick=${() => {
                      onChangeKind(opt.id);
                      onClose();
                    }}
                  >
                    ${opt.label}
                  </button>
                `,
              )}
            </div>
          `
        : null}
    <//>
  `;
}

// ── Item sheet: the one menu of a file or folder, from "more", right click and a long press ────

export function ItemSheet({
  machine,
  entry,
  caps,
  deviceNoun = 'phone',
  technical = false,
  isStarred = false,
  isPinned = false,
  showWhere = false,
  onStartSelect = null,
  onSendTo = null,
  onDownload = null,
  onReveal = null,
  onToggleStar = null,
  onTogglePin = null,
  onRename = null,
  onDelete = null,
  onClose,
}) {
  useMenu(onClose);
  if (!entry) return null;
  const fullName = entry.name || baseFileName(entry.path || '');
  const isDir = entry.kind === 'dir';
  const facts = [
    plainCategoryLabel(entry),
    !isDir && entry.size != null ? formatBytes(entry.size) : null,
    entry.mtime ? formatRelativeTime(entry.mtime) : null,
  ]
    .filter(Boolean)
    .join(', ');
  const where = parentFilePath(entry.path);
  // Closes first, so what the action opens next is not put under this sheet.
  const then = (action, ...args) => () => {
    onClose();
    action(...args);
  };

  return html`
    <${Sheet} entry=${false} className="files-sheet files-menu" title=${fullName} onClose=${onClose}>
      <p class="sheet-sub">
        ${facts}
        ${showWhere && !technical && machine && where
          ? html`<span class="sheet-where">${machine}, ${formatPathForDisplay(where)}</span>`
          : null}
      </p>
      ${technical
        ? html`
            <dl class="kv sheet-tech">
              ${!isDir && entry.size != null ? html`<dt>size</dt><dd>${entry.size} bytes</dd>` : null}
              ${entry.mtime ? html`<dt>mtime</dt><dd>${entry.mtime}</dd>` : null}
              ${entry.mode ? html`<dt>mode</dt><dd>${entry.mode}</dd>` : null}
              ${entry.path ? html`<dt>path</dt><dd>${machine ? `${machine}:${entry.path}` : entry.path}</dd>` : null}
            </dl>
          `
        : null}

      <div class="list">
        ${(caps?.hasTransfer || caps?.hasDownload) && onSendTo
          ? html`<${SheetAction} icon="send" label="Send to" onClick=${() => onSendTo([entry])} />`
          : null}
        ${!isDir && caps?.hasDownload && onDownload
          ? html`<${SheetAction} icon="download" label=${`Download to this ${deviceNoun}`} onClick=${then(onDownload, entry)} />`
          : null}
        ${onReveal ? html`<${SheetAction} icon="files" label=${revealLabel()} onClick=${then(onReveal, entry)} />` : null}
        ${onStartSelect ? html`<${SheetAction} icon="check" label="Select" onClick=${() => onStartSelect(entry.path)} />` : null}
      </div>
      <div class="list">
        ${caps?.hasFavWrite && onToggleStar
          ? html`<${SheetAction} icon="star" label=${isStarred ? 'Remove star' : 'Star'} onClick=${then(onToggleStar, entry)} />`
          : null}
        ${caps?.hasFavWrite && onTogglePin
          ? html`<${SheetAction} icon="pin" label=${isPinned ? 'Unpin from Files' : 'Pin to Files'} onClick=${then(onTogglePin, entry)} />`
          : null}
        ${caps?.hasMove && onRename
          ? html`<${SheetAction} icon="pencil" label="Rename" shortcuts="F2" onClick=${() => onRename(entry)} />`
          : null}
        <${CopyAction} text=${fullName} label="Copy name" />
        ${entry.path
          ? html`<${CopyAction} text=${technical && machine ? `${machine}:${entry.path}` : entry.path} label="Copy path" />`
          : null}
      </div>
      ${caps?.hasRemove && onDelete
        ? html`
            <div class="list">
              <${SheetAction} icon="bin" label="Delete" danger=${true} shortcuts="Delete" onClick=${() => onDelete([entry])} />
            </div>
          `
        : null}
    <//>
  `;
}

// ── Folder More sheet ────────────────────────────────────────────────────────────────────────

export function FolderMoreSheet({
  machine,
  path,
  caps,
  deviceNoun = 'phone',
  sortPref,
  kindFilter = '',
  showHidden,
  isStarred,
  isPinned,
  onOpenSort,
  onGoTo,
  onNewFolder,
  onUpload,
  onToggleStarFolder,
  onTogglePinFolder,
  onToggleHidden,
  onClose,
}) {
  useMenu(onClose);
  const folderName = folderDisplayName(path);
  const order = sortDescription(sortPref);
  const then = (action) => () => {
    onClose();
    action?.();
  };
  return html`
    <${Sheet} entry=${false} className="files-sheet files-menu of-folder" title=${folderName} onClose=${onClose}>
      <div class="list">
        ${caps?.hasMkdir
          ? html`<${SheetAction} icon="folder-add" label="New folder" shortcuts="Control+Shift+N Meta+Shift+N" onClick=${onNewFolder || onClose} />`
          : null}
        ${caps?.hasUpload && onUpload
          ? html`<${SheetAction} icon="upload" label=${`Add from this ${deviceNoun}`} onClick=${then(onUpload)} />`
          : null}
        ${onGoTo
          ? html`<${SheetAction} icon="link" label="Go to folder" shortcuts="Control+Shift+G Meta+Shift+G" onClick=${onGoTo} />`
          : null}
      </div>
      <div class="list">
        ${onOpenSort
          ? html`<${SheetAction}
              icon="sort"
              label="Sort and filter"
              fact=${kindFilter ? 'Filtered' : order[0].toUpperCase() + order.slice(1)}
              onClick=${onOpenSort}
            />`
          : null}
        <label class="row switch row-switch sheet-action">
          <span class="place-icon" aria-hidden="true"><${Icon} name="eye" /></span>
          <span class="body"><span class="title">Show hidden files</span></span>
          <input
            type="checkbox"
            checked=${showHidden}
            onChange=${(e) => onToggleHidden && onToggleHidden(e.target.checked)}
          />
        </label>
      </div>
      <div class="list">
        ${caps?.hasFavWrite && onToggleStarFolder
          ? html`
              <${SheetAction} icon="star" label=${isStarred ? 'Remove star' : 'Star this folder'} onClick=${then(onToggleStarFolder)} />
              <${SheetAction} icon="pin" label=${isPinned ? 'Unpin from Files' : 'Pin to Files'} onClick=${then(onTogglePinFolder)} />
            `
          : null}
        <${CopyAction} text=${folderName} label="Copy name" />
        <${CopyAction} text=${path} label="Copy path" />
      </div>
    <//>
  `;
}

// ── New folder & Rename sheets ───────────────────────────────────────────────────────────────

// Finalize focus and stem selection in the same commit as Sheet, before the first keystroke.
function useNameField(selectStem = false) {
  const ref = useRef(null);
  useLayoutEffect(() => {
    const field = ref.current;
    if (!field) return;
    field.focus();
    const dot = field.value.lastIndexOf('.');
    field.setSelectionRange(0, selectStem && dot > 0 ? dot : field.value.length);
  }, []);
  return ref;
}

export function GoToFolderSheet({ machine, path, onGo, onClose }) {
  const [target, setTarget] = useState(path);
  const field = useNameField();
  return html`
    <${Sheet} entry=${false} className="files-sheet" title="Go to folder" onClose=${onClose}>
      <form onSubmit=${(e) => {
        e.preventDefault();
        if (target.trim()) onGo(target.trim());
      }}>
        <label class="field">
          <span>Folder path on ${machine}</span>
          <input ref=${field} class="input plain" type="text" value=${target}
            onInput=${(e) => setTarget(e.target.value)}
            autocomplete="off" autocapitalize="off" spellcheck=${false} />
        </label>
        <div class="actions">
          <button type="button" class="btn" onClick=${onClose}>Cancel</button>
          <button type="submit" class="btn primary" disabled=${!target.trim()}>Go</button>
        </div>
      </form>
    <//>
  `;
}

export function NewFolderSheet({ machine, parentPath, link, capsStore = null, folderChanges = null, onCreated, onClose }) {
  const field = useNameField();
  const [name, setName] = useState('');
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);

  async function submit(e) {
    e.preventDefault();
    const trimmed = name.trim();
    if (!trimmed || trimmed.includes('/') || trimmed.includes('\\')) {
      setError({ message: 'Enter a folder name without slashes.' });
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const target = joinFilePath(parentPath, trimmed);
      if (capsStore) {
        await capsStore.call('fs.mkdir', { path: target, parents: false }, { on: machine, optional: ['parents'] });
      } else {
        await link.call('fs.mkdir', { path: target, parents: false }, { on: machine });
      }
      if (folderChanges) {
        folderChanges.changed(machine, parentPath, { reason: 'mkdir' });
      }
      onClose();
      if (onCreated) onCreated(target);
    } catch (err) {
      setError(err);
      setBusy(false);
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="New folder" onClose=${onClose}>
      <form onSubmit=${submit}>
        <label class="field">
          <span>Folder name</span>
          <input
            ref=${field}
            class="input plain"
            type="text"
            value=${name}
            onInput=${(e) => setName(e.target.value)}
            placeholder="Holiday 2026"
            autocomplete="off"
          />
        </label>
        ${error ? html`<${Notice} error=${error} />` : null}
        <div class="actions">
          <button type="button" class="btn" onClick=${onClose}>Cancel</button>
          <button type="submit" class="btn primary" disabled=${busy || !name.trim()} aria-busy=${busy ? 'true' : undefined}>
            Create
          </button>
        </div>
      </form>
    <//>
  `;
}

export function RenameSheet({ machine, entry, link, capsStore = null, folderChanges = null, onRenamed, onClose }) {
  const field = useNameField(entry?.kind !== 'dir');
  const [name, setName] = useState(entry?.name || baseFileName(entry?.path || ''));
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);

  async function submit(e) {
    e.preventDefault();
    const trimmed = name.trim();
    if (!trimmed || trimmed.includes('/') || trimmed.includes('\\')) {
      setError({ message: 'Enter a name without slashes.' });
      return;
    }
    const parent = parentFilePath(entry.path);
    const nextPath = joinFilePath(parent, trimmed);
    if (nextPath === entry.path) {
      onClose();
      return;
    }
    setBusy(true);
    setError(null);
    try {
      if (capsStore) {
        await capsStore.call(
          'fs.move',
          { from: entry.path, to: nextPath, overwrite: false },
          { on: machine, optional: ['overwrite'] },
        );
      } else {
        await link.call('fs.move', { from: entry.path, to: nextPath, overwrite: false }, { on: machine });
      }
      if (folderChanges) {
        folderChanges.changed(machine, parent || '~', { reason: 'rename' });
      }
      onClose();
      if (onRenamed) onRenamed(nextPath, trimmed);
    } catch (err) {
      setError(err);
      setBusy(false);
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="Rename" onClose=${onClose}>
      <form onSubmit=${submit}>
        <label class="field">
          <span>New name</span>
          <input
            ref=${field}
            class="input plain"
            type="text"
            value=${name}
            onInput=${(e) => setName(e.target.value)}
            autocomplete="off"
          />
        </label>
        ${error ? html`<${Notice} error=${error} />` : null}
        <div class="actions">
          <button type="button" class="btn" onClick=${onClose}>Cancel</button>
          <button type="submit" class="btn primary" disabled=${busy || !name.trim()} aria-busy=${busy ? 'true' : undefined}>
            Rename
          </button>
        </div>
      </form>
    <//>
  `;
}

// ── Search More filters sheet ────────────────────────────────────────────────────────────────

export function SearchFiltersSheet({ size, changed, onApply, onClose }) {
  const [nextSize, setNextSize] = useState(size || '');
  const [nextChanged, setNextChanged] = useState(changed || '');

  const sizeOptions = [
    { id: '', label: 'Any size' },
    { id: 'small', label: 'Under 1 MB' },
    { id: 'medium', label: '1 MB – 100 MB' },
    { id: 'large', label: 'Over 100 MB' },
  ];
  const changedOptions = [
    { id: '', label: 'Any time' },
    { id: 'day', label: 'Past 24 hours' },
    { id: 'week', label: 'Past week' },
    { id: 'month', label: 'Past month' },
    { id: 'year', label: 'Past year' },
  ];

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="More filters" onClose=${onClose}>
      <p class="label">Size</p>
      <div class="chips file-chips" role="group" aria-label="File size">
        ${sizeOptions.map(
          (opt) => html`
            <button
              key=${opt.id || 'any'}
              type="button"
              class="chip-btn"
              aria-pressed=${nextSize === opt.id ? 'true' : 'false'}
              onClick=${() => setNextSize(opt.id)}
            >
              ${opt.label}
            </button>
          `,
        )}
      </div>

      <p class="label">Changed</p>
      <div class="chips file-chips" role="group" aria-label="Changed date">
        ${changedOptions.map(
          (opt) => html`
            <button
              key=${opt.id || 'any'}
              type="button"
              class="chip-btn"
              aria-pressed=${nextChanged === opt.id ? 'true' : 'false'}
              onClick=${() => setNextChanged(opt.id)}
            >
              ${opt.label}
            </button>
          `,
        )}
      </div>

      <div class="actions">
        <button
          type="button"
          class="btn"
          onClick=${() => {
            onApply({ size: '', changed: '' });
            onClose();
          }}
        >
          Clear
        </button>
        <button
          type="button"
          class="btn primary"
          onClick=${() => {
            onApply({ size: nextSize, changed: nextChanged });
            onClose();
          }}
        >
          Apply
        </button>
      </div>
    <//>
  `;
}

// ── Sync folder action sheets ────────────────────────────────────────────────────────────────

export function SyncConflictsSheet({ syncFolder, localNode, link, folderChanges = null, onChanged, onClose }) {
  const [conflicts, setConflicts] = useState(syncFolder?.conflicts || []);
  const [busyPath, setBusyPath] = useState('');
  const [error, setError] = useState(null);

  useEffect(() => {
    let alive = true;
    link
      .call('sync.conflicts', { id: syncFolder.id }, { on: localNode })
      .then((res) => {
        if (alive && Array.isArray(res?.conflicts)) setConflicts(res.conflicts);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [syncFolder.id]);

  async function resolve(c, keep) {
    setBusyPath(c.path);
    setError(null);
    try {
      await link.call('sync.resolve', { id: syncFolder.id, path: c.path, keep }, { on: localNode });
      if (folderChanges) {
        for (const mem of syncFolder?.members || []) {
          if (!mem?.machine || !mem?.path) continue;
          const full = joinFilePath(mem.path, c.path);
          folderChanges.changed(mem.machine, parentFilePath(full) || mem.path, { reason: 'sync-resolve' });
        }
      }
      setConflicts((prev) => prev.filter((item) => item.path !== c.path));
      if (onChanged) onChanged();
    } catch (err) {
      setError(err);
    } finally {
      setBusyPath('');
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="Files with two versions" onClose=${onClose}>
      ${error ? html`<${Notice} error=${error} />` : null}
      ${conflicts.length === 0
        ? html`<div class="empty">No files have two versions right now.</div>`
        : html`
            <${FileNameList} className="list" lines=${2}>
              ${conflicts.map(
                (c, idx) => html`
                  <div class="row" key=${c.path} role="group" aria-label=${c.path}>
                    <div class="body">
                      <${FileName}
                        className="title fn-title"
                        name=${c.path}
                        before=${idx > 0 ? conflicts[idx - 1].path : null}
                        after=${idx + 1 < conflicts.length ? conflicts[idx + 1].path : null}
                        lines=${2}
                      />
                      <span class="sub wrap">${c.summary || 'Both versions are kept.'}</span>
                      <div class="row-actions">
                        <button
                          type="button"
                          class="btn small"
                          disabled=${busyPath === c.path}
                          onClick=${() => resolve(c, 'newer')}
                        >
                          Keep newer
                        </button>
                        <button
                          type="button"
                          class="btn small"
                          disabled=${busyPath === c.path}
                          onClick=${() => resolve(c, 'both')}
                        >
                          Keep both
                        </button>
                      </div>
                    </div>
                  </div>
                `,
              )}
            <//>
          `}
    <//>
  `;
}

export function SyncBinSheet({ syncFolder, localNode, link, folderChanges = null, onChanged, onClose }) {
  const [entries, setEntries] = useState(syncFolder?.bin || []);
  const [busyPath, setBusyPath] = useState('');
  const [error, setError] = useState(null);

  useEffect(() => {
    let alive = true;
    link
      .call('sync.bin', { id: syncFolder.id }, { on: localNode })
      .then((res) => {
        if (alive && Array.isArray(res?.entries)) setEntries(res.entries);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [syncFolder.id]);

  async function restore(item) {
    setBusyPath(item.path);
    setError(null);
    try {
      await link.call('sync.restore', { id: syncFolder.id, path: item.path }, { on: localNode });
      if (folderChanges) {
        for (const mem of syncFolder?.members || []) {
          if (!mem?.machine || !mem?.path) continue;
          const full = joinFilePath(mem.path, item.path);
          folderChanges.changed(mem.machine, parentFilePath(full) || mem.path, { reason: 'sync-restore' });
        }
      }
      setEntries((prev) => prev.filter((e) => e.path !== item.path));
      if (onChanged) onChanged();
    } catch (err) {
      setError(err);
    } finally {
      setBusyPath('');
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="Bin" onClose=${onClose}>
      <p class="sheet-sub">Deleted files stay here for 30 days.</p>
      ${error ? html`<${Notice} error=${error} />` : null}
      ${entries.length === 0
        ? html`<div class="empty">The bin is empty.</div>`
        : html`
            <${FileNameList} className="list" lines=${2}>
              ${entries.map(
                (item, idx) => html`
                  <div class="row" key=${item.path} role="group" aria-label=${item.path}>
                    <span class="body">
                      <${FileName}
                        className="title fn-title"
                        name=${item.path}
                        before=${idx > 0 ? entries[idx - 1].path : null}
                        after=${idx + 1 < entries.length ? entries[idx + 1].path : null}
                        lines=${2}
                      />
                      <span class="sub">
                        ${formatBytes(item.size)}, deleted ${formatRelativeTime(item.deleted_at)}
                      </span>
                    </span>
                    <button
                      type="button"
                      class="btn small"
                      disabled=${busyPath === item.path}
                      aria-busy=${busyPath === item.path ? 'true' : undefined}
                      onClick=${() => restore(item)}
                    >
                      Restore
                    </button>
                  </div>
                `,
              )}
            <//>
          `}
    <//>
  `;
}

export function SyncAddMachineSheet({ syncFolder, localNode, machines, link, onChanged, onClose }) {
  const existing = new Set((syncFolder?.members || []).map((m) => m.machine));
  const candidates = (machines || []).filter((m) => !existing.has(m.name));
  const [machine, setMachine] = useState(candidates[0]?.name || '');
  const [path, setPath] = useState(`/home/me/${syncFolder?.name || 'Synced'}`);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);

  async function submit(e) {
    e.preventDefault();
    if (!machine || !path.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await link.call('sync.add', { id: syncFolder.id, machine, path: path.trim() }, { on: localNode });
      if (onChanged) onChanged();
      onClose();
    } catch (err) {
      setError(err);
      setBusy(false);
    }
  }

  return html`
    <${Sheet} entry=${false} className="files-sheet" title="Add a machine" onClose=${onClose}>
      ${candidates.length === 0
        ? html`<div class="empty">Every machine in your fleet is already in ${syncFolder?.name}.</div>`
        : html`
            <form onSubmit=${submit}>
              <label class="field">
                <span>Machine</span>
                <select value=${machine} onChange=${(e) => setMachine(e.target.value)}>
                  ${candidates.map((m) => html`<option key=${m.name} value=${m.name}>${m.name}</option>`)}
                </select>
              </label>
              <label class="field">
                <span>Folder path on ${machine}</span>
                <input
                  class="input"
                  type="text"
                  value=${path}
                  onInput=${(e) => setPath(e.target.value)}
                />
              </label>
              ${error ? html`<${Notice} error=${error} />` : null}
              <div class="actions">
                <button type="button" class="btn" onClick=${onClose}>Cancel</button>
                <button type="submit" class="btn primary" disabled=${busy} aria-busy=${busy ? 'true' : undefined}>
                  Add ${machine}
                </button>
              </div>
            </form>
          `}
    <//>
  `;
}

export function MissingItemSheet({
  title,
  subtitle,
  showFindIt = true,
  removeLabel = 'Remove from favourites',
  onFindIt,
  onRemove,
  onClose,
}) {
  return html`
    <${Sheet} entry=${false} className="files-sheet" title=${title} onClose=${onClose}>
      ${subtitle ? html`<p class="sheet-sub">${subtitle}</p>` : null}
      <div class="list">
        ${showFindIt && onFindIt
          ? html`
              <${SheetAction} icon="search" label="Find it" onClick=${() => onFindIt()} />
            `
          : null}
        ${onRemove
          ? html`
              <${SheetAction}
                icon="close"
                label=${removeLabel}
                onClick=${() => {
                  onClose();
                  onRemove();
                }}
              />
            `
          : null}
      </div>
    <//>
  `;
}
