// Files tab views: Home (Pinned, Kept in sync, Machines, More), Folder (list & grid with batched
// thumbnails, 5 000-entry paging, swipe actions, long-press selection), Search, Favourites, Recent,
// and Kept-in-sync folder detail.

import { machineRefused } from '../lib/activity.js';
import { isOn, isSilence, machineDot } from '../lib/fleet.js';
import {
  html,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import {
  baseFileName,
  changedPresetCutoff,
  computeVirtualGridWindow,
  createThumbQueue,
  createVirtualListLayout,
  detectFileCapabilities,
  entryCategory,
  entryIconName,
  extensionFromName,
  filterEntries,
  findRequests,
  folderDisplayName,
  formatFolderTotal,
  formatPathForDisplay,
  formatShowingCount,
  isThumbEligible,
  parentFilePath,
  selectAllLabel,
  selectionSummary,
  shouldDefaultToGrid,
  sizePresetBounds,
  sortDescription,
  sortEntries,
  splitFileCrumbs,
} from '../lib/files.js';
import {
  readFolderViewMode,
  readRecentFiles,
  recordRecentFile,
  removePathFromRecents,
  writeFolderViewMode,
} from '../lib/files-store.js';
import {
  applyPathChange,
  applyPathRemoved,
  buildFindItHref,
  findNearestExistingParent,
  isFileNotFoundError,
  pathMatchesTarget,
  rewriteMatchedPath,
} from '../lib/path-change.js';
import { isPairingError, plainErrorMessage } from '../lib/errors.js';
import { joinNames } from '../lib/manage.js';
import { createCoalescedRefetch, STALE_AFTER_MS } from '../lib/folder-changes.js';
import { formatBytes, formatElapsed, formatRelativeTime, primaryDisk, shortName } from '../lib/format.js';
import { formatMachineStateLine } from '../lib/machine-monitor.js';
import {
  isRealMachineName,
  migrateLocalFavouritesOnNode,
  normalizeFavouritesMachine,
  PENDING_LOCAL_MACHINE_NAME,
} from '../lib/local-machine.js';
import { routeHref } from '../lib/route.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import { thumbCacheKey } from '../lib/thumb-cache.js';
import { canAskAgain, Empty, Loading, MachineAway, Notice, OlderMachineNote, ProgressBar, SwipeRow, UnreadNotice, useAskAgain } from './common.js';
import {
  FolderMoreSheet,
  GoToFolderSheet,
  ItemSheet,
  MissingItemSheet,
  NewFolderSheet,
  RenameSheet,
  SearchFiltersSheet,
  SendToSheet,
  SortSheet,
  SyncAddMachineSheet,
  SyncBinSheet,
  SyncConflictsSheet,
} from './files-sheets.js';
import { FileName, FileNameList, FileNameSingle } from './file-name.js';
import { FilesViewer } from './files-viewer.js';
import { change, readAgain, sayLate, useChanges, useLastSaid, useReadAgain } from './kept.js';
import { goUp } from '../lib/history.js';
import { canDropInto, sendWithinMachine } from '../lib/files-local.js';
import { useFileDrag } from './files-drag.js';
import { FolderPath, SelectSlot, folderOrder, nextAfterDelete, useFolderNavigation } from './folder-navigation.js';
import { SplitView } from './split-view.js';

/** What each machine last said of them. */
const lastFavourites = new Map();
const lastSyncFolders = new Map();
/** Not known yet, which is not the same as an empty list. */
const NONE = Object.freeze([]);

const PAGE_SIZE = 200;
const NEXT_PAGE_SIZE = 500;
const RENDER_STEP = 120;
const LONG_PRESS_MS = 450;
const LONG_PRESS_MOVE_TOLERANCE_PX = 8;
const VIRTUAL_MIN_ITEMS = 60;
const VIRTUAL_GRID_MIN_ITEMS = 60;
const INITIAL_ROW_HEIGHT_FALLBACK_PX = 56;
const RECENT_STAT_CACHE_TTL_MS = 5 * 60 * 1000;
const PEER_FAV_CONCURRENCY = 4;
const RECENT_STAT_CONCURRENCY_PER_MACHINE = 4;

const withFavourites = (caps, kept) => (kept || !caps?.hasFavWrite ? caps : { ...caps, hasFavWrite: false });

function missingReasonSubtitle({ gone, machine }) {
  const why = { bin: 'In the bin', volume: 'Drive not connected' }[gone] || 'Moved or deleted';
  return `${why} on ${shortName(machine)}`;
}

function isFavouriteMissing(item, reachableMap) {
  if (!item || item.exists !== false) return false;
  if (reachableMap && reachableMap.has(item.machine) && !reachableMap.get(item.machine)) {
    return false;
  }
  return true;
}

async function runWithConcurrency(items, limit, worker) {
  const queue = [...items];
  const workers = Array.from({ length: Math.min(limit, queue.length) }, async () => {
    while (queue.length > 0) {
      const next = queue.shift();
      await worker(next);
    }
  });
  await Promise.all(workers);
}

function findScrollParent(el) {
  let node = el?.parentElement || null;
  while (node && node !== document.body && node !== document.documentElement) {
    const oy = window.getComputedStyle ? window.getComputedStyle(node).overflowY : '';
    if (oy === 'auto' || oy === 'scroll' || oy === 'overlay') return node;
    node = node.parentElement;
  }
  return document.scrollingElement || document.documentElement;
}

function readViewportMetrics(containerEl) {
  const scroller = findScrollParent(containerEl);
  const isDoc =
    !scroller || scroller === document.documentElement || scroller === document.body;
  const listRect = containerEl.getBoundingClientRect();
  const listStyle = window.getComputedStyle ? window.getComputedStyle(containerEl) : null;
  const listBorderTop = listStyle ? parseFloat(listStyle.borderTopWidth) || 0 : 0;
  let scrollerTop = 0;
  let scrollTop = 0;
  let viewportHeight = typeof window !== 'undefined' ? window.innerHeight || 720 : 720;
  let padTop = 0;
  let padBottom = 0;

  if (isDoc) {
    scrollTop = window.scrollY || scroller?.scrollTop || 0;
    viewportHeight = window.innerHeight || 720;
  } else {
    const sr = scroller.getBoundingClientRect();
    scrollerTop = sr.top;
    scrollTop = scroller.scrollTop;
    viewportHeight = scroller.clientHeight || sr.height || window.innerHeight || 720;
    const cs = window.getComputedStyle ? window.getComputedStyle(scroller) : null;
    if (cs) {
      padTop = parseFloat(cs.paddingTop) || 0;
      padBottom =
        (parseFloat(cs.paddingBottom) || 0) + (parseFloat(cs.scrollPaddingBottom) || 0);
    }
  }

  const listTop = listRect.top - scrollerTop + scrollTop + listBorderTop;
  const scrollOffset = scrollTop - listTop;

  let stickyTop = 0;
  const whereEl = !isDoc
    ? scroller.querySelector('.folder-head, .where')
    : document.querySelector('.folder-head, .where');
  if (whereEl) {
    const wr = whereEl.getBoundingClientRect();
    if (wr.height > 0 && wr.top <= scrollerTop + padTop + 8) {
      stickyTop = wr.height;
    }
  }

  return {
    scroller,
    isDoc,
    scrollTop,
    scrollerTop,
    listTop,
    scrollOffset,
    viewportHeight,
    padTop,
    padBottom,
    stickyTop,
    listWidth: containerEl.clientWidth || listRect.width || 0,
  };
}

/**
 * Measures the live one-line row height from mounted `.vlist-item` rows (never a hardcoded
 * constant). Prefers a measured single-line fitted row, then a pending one-line row, and finally
 * derives the exact single-line height from a multi-line row using live thumb/body/padding/border
 * geometry so folders where every name wraps still estimate unmeasured rows with live metrics.
 */
function measureLiveOneLineHeight(listEl) {
  if (!listEl) return null;
  let readyZeroIdxHeight = null;
  let pendingHeight = null;
  let borderWidthSample = null;
  let multiLineSample = null;

  for (const child of listEl.children) {
    if (!child.classList?.contains('vlist-item')) continue;
    const rectH = child.getBoundingClientRect().height;
    if (!(rectH > 1)) continue;
    const idxAttr = child.dataset?.vlistIndex;
    const isFirst = idxAttr === '0';
    if (!isFirst && borderWidthSample === null) {
      const bw = window.getComputedStyle ? parseFloat(window.getComputedStyle(child).borderTopWidth) : 0;
      if (Number.isFinite(bw)) borderWidthSample = bw;
    }

    const slot = child.querySelector('.fn-slot');
    if (slot) {
      const ready = slot.getAttribute('data-fn-ready') === '1';
      if (ready) {
        const lines = slot.querySelectorAll('.fn-line');
        if (lines.length === 1) {
          if (!isFirst) return rectH;
          if (readyZeroIdxHeight === null) readyZeroIdxHeight = rectH;
        } else if (lines.length > 1 && !multiLineSample) {
          multiLineSample = { child, lines, isFirst };
        }
      } else if (!isFirst && pendingHeight === null) {
        pendingHeight = rectH;
      }
    } else if (!isFirst && pendingHeight === null) {
      pendingHeight = rectH;
    }
  }

  const divider = borderWidthSample ?? 1;
  if (readyZeroIdxHeight !== null) return readyZeroIdxHeight + divider;
  if (pendingHeight !== null) return pendingHeight;

  if (multiLineSample) {
    const { child, lines, isFirst } = multiLineSample;
    const rowEl = child.querySelector('.row');
    const bodyEl = rowEl?.querySelector('.body');
    const thumbEl = rowEl?.querySelector('.thumb');
    const lineH = lines[0]?.getBoundingClientRect().height || 0;
    if (rowEl && bodyEl && lineH > 0) {
      const cs = window.getComputedStyle(rowEl);
      const padY = (parseFloat(cs.paddingTop) || 0) + (parseFloat(cs.paddingBottom) || 0);
      const minH = parseFloat(cs.minHeight) || 0;
      const thumbH = thumbEl ? thumbEl.getBoundingClientRect().height : 0;
      const bodyH = bodyEl.getBoundingClientRect().height;
      const oneLineBodyH = Math.max(0, bodyH - Math.max(0, lines.length - 1) * lineH);
      const itemBorder = isFirst
        ? divider
        : parseFloat(window.getComputedStyle(child).borderTopWidth) || 0;
      const derived = Math.max(minH, Math.max(thumbH, oneLineBodyH) + padY) + itemBorder;
      if (derived > 1) return derived;
    }
  }

  return null;
}

function setSpacerHeight(el, heightPx) {
  if (!el) return;
  const h = Math.max(0, Math.round(heightPx));
  el.style.height = `${h}px`;
  el.dataset.empty = h === 0 ? 'true' : 'false';
}

function VirtualFileList({
  items,
  renderRow,
  resetKey,
  onNearEnd = null,
  returnTarget = null,
  onReturnHandled = null,
  lines = 2,
  link = null,
  refreshSeq = 0,
}) {
  const listRef = useRef(null);
  const topSpacerRef = useRef(null);
  const bottomSpacerRef = useRef(null);
  const layoutRef = useRef(null);
  if (!layoutRef.current) {
    layoutRef.current = createVirtualListLayout({
      estimatedHeight: INITIAL_ROW_HEIGHT_FALLBACK_PX,
    });
  }
  const layout = layoutRef.current;

  const prevResetKeyRef = useRef(resetKey);
  const lastListWidthRef = useRef(0);
  const lastScrollerBoxRef = useRef({ w: 0, h: 0, clientH: 0, padBottom: 0 });
  const observedRowsRef = useRef(new Set());
  const rowRoRef = useRef(null);
  const nearEndForCountRef = useRef(-1);
  const handledReturnTokenRef = useRef(0);
  const onNearEndRef = useRef(onNearEnd);
  onNearEndRef.current = onNearEnd;
  const linkRef = useRef(link);
  linkRef.current = link;

  const total = items.length;
  const totalRef = useRef(total);
  totalRef.current = total;
  const virtualized = total > VIRTUAL_MIN_ITEMS;

  // Keep the layout index synchronized with `items` during render so offsets and window bounds are
  // always valid before paint.
  const resetChanged = prevResetKeyRef.current !== resetKey;
  if (resetChanged) {
    prevResetKeyRef.current = resetKey;
    layout.resetMeasurements();
    lastListWidthRef.current = 0;
    nearEndForCountRef.current = -1;
  }

  const itemKeys = useMemo(() => items.map((e, i) => e?.path || String(i)), [items]);
  layout.syncItems(itemKeys);

  const [win, setWin] = useState(() =>
    layout.computeWindow({
      scrollOffset: 0,
      viewportHeight: typeof window !== 'undefined' ? window.innerHeight || 720 : 720,
      overscanPx: 640,
    }),
  );

  // Clamp/recompute synchronously if `resetKey` changed or `total` changed before effects run.
  const effectiveWin = useMemo(() => {
    if (!virtualized) {
      return { start: 0, end: total, topPad: 0, bottomPad: 0, totalHeight: 0 };
    }
    if (resetChanged || (win.end === 0 && total > 0)) {
      const vp = typeof window !== 'undefined' ? window.innerHeight || 720 : 720;
      return layout.computeWindow({
        scrollOffset: 0,
        viewportHeight: vp,
        overscanPx: Math.max(600, Math.round(vp * 0.85)),
      });
    }
    const start = Math.max(0, Math.min(total, win.start));
    const end = Math.max(start, Math.min(total, win.end));
    const totalHeight = layout.getTotalHeight();
    return {
      start,
      end,
      topPad: Math.round(layout.getOffset(start)),
      bottomPad: Math.round(Math.max(0, totalHeight - layout.getOffset(end))),
      totalHeight: Math.round(totalHeight),
    };
  }, [virtualized, total, resetChanged, win.start, win.end, itemKeys]);

  const winRef = useRef(effectiveWin);
  winRef.current = effectiveWin;

  const syncWindowFromDom = useCallback(
    ({ forceImmediate = false } = {}) => {
      const listEl = listRef.current;
      const count = totalRef.current;
      if (!listEl || count <= VIRTUAL_MIN_ITEMS) return;
      const m = readViewportMetrics(listEl);
      const overscanPx = Math.max(600, Math.round(m.viewportHeight * 0.85));
      const minBufferPx = forceImmediate ? 0 : Math.max(280, Math.round(overscanPx * 0.45));

      const next = layout.computeWindow({
        scrollOffset: m.scrollOffset,
        viewportHeight: m.viewportHeight,
        overscanPx,
        minBufferPx,
        prevWindow: forceImmediate ? null : winRef.current,
      });

      if (typeof onNearEndRef.current === 'function' && count > 0 && isForegroundVisible(linkRef.current)) {
        const preloadMargin = Math.max(400, Math.round(m.viewportHeight * 0.75));
        const nearBottom =
          m.scrollOffset + m.viewportHeight + preloadMargin >= layout.getTotalHeight();
        if (nearBottom && nearEndForCountRef.current !== count) {
          const triggered = onNearEndRef.current();
          if (triggered !== false) {
            nearEndForCountRef.current = count;
          }
        }
      }

      const cur = winRef.current;
      if (next.start !== cur.start || next.end !== cur.end) {
        winRef.current = next;
        setWin(next);
      } else if (next.topPad !== cur.topPad || next.bottomPad !== cur.bottomPad) {
        winRef.current = next;
        setSpacerHeight(topSpacerRef.current, next.topPad);
        setSpacerHeight(bottomSpacerRef.current, next.bottomPad);
      }
    },
    [layout],
  );

  const measureMountedAndStabilize = useCallback(
    (targetElements = null) => {
      const listEl = listRef.current;
      if (!listEl || totalRef.current <= VIRTUAL_MIN_ITEMS) return;
      const m = readViewportMetrics(listEl);
      const unobstructedTop = m.scrollerTop + m.padTop + m.stickyTop;

      // If list width changed (window resize, orientation change, split-pane resize), previously
      // measured heights for wrapped names may no longer match. Keep the visible anchor pinned.
      if (
        m.listWidth > 1 &&
        lastListWidthRef.current > 1 &&
        Math.abs(m.listWidth - lastListWidthRef.current) > 1
      ) {
        let anchorKey = null;
        let anchorVisualTop = 0;
        for (const child of listEl.children) {
          if (!child.classList?.contains('vlist-item')) continue;
          const r = child.getBoundingClientRect();
          if (r.height > 0 && r.top >= unobstructedTop - 0.5) {
            anchorKey = child.dataset?.vlistKey || null;
            anchorVisualTop = r.top - m.scrollerTop;
            break;
          }
        }
        lastListWidthRef.current = m.listWidth;
        const liveOneLine = measureLiveOneLineHeight(listEl);
        layout.resetMeasurements({ estimatedHeight: liveOneLine });

        const allUpdates = [];
        for (const child of listEl.children) {
          if (!child.classList?.contains('vlist-item')) continue;
          const idx = Number(child.dataset?.vlistIndex);
          const key = child.dataset?.vlistKey;
          const h = child.getBoundingClientRect().height;
          if (Number.isInteger(idx) && key !== undefined && h > 1) {
            allUpdates.push({ index: idx, key, height: h });
          }
        }
        layout.applyMeasurements({
          updates: allUpdates,
          estimatedHeight: liveOneLine,
          scrollOffset: 0,
        });

        const cur = winRef.current;
        const totalH = layout.getTotalHeight();
        setSpacerHeight(topSpacerRef.current, layout.getOffset(cur.start));
        setSpacerHeight(bottomSpacerRef.current, totalH - layout.getOffset(cur.end));

        if (anchorKey !== null && m.scrollTop > 1) {
          const anchorIdx = layout.indexOfKey(anchorKey);
          if (anchorIdx >= 0) {
            const nextTop = Math.max(0, m.listTop + layout.getOffset(anchorIdx) - anchorVisualTop);
            if (Math.abs(nextTop - m.scrollTop) >= 0.5) {
              if (m.isDoc) window.scrollTo(0, nextTop);
              else m.scroller.scrollTop = nextTop;
            }
          }
        }
        syncWindowFromDom({ forceImmediate: true });
        return;
      }

      if (lastListWidthRef.current === 0 && m.listWidth > 1) {
        lastListWidthRef.current = m.listWidth;
      }

      const liveOneLine = measureLiveOneLineHeight(listEl);
      const updates = [];
      const source = targetElements || listEl.children;
      for (const child of source) {
        if (!child || !child.isConnected || !child.classList?.contains('vlist-item')) continue;
        const idx = Number(child.dataset?.vlistIndex);
        const key = child.dataset?.vlistKey;
        const h = child.getBoundingClientRect().height;
        if (Number.isInteger(idx) && key !== undefined && h > 1) {
          updates.push({ index: idx, key, height: h });
        }
      }

      // Anchor on the first row visible below any sticky header / top padding when scrolled away
      // from the top so rows off-screen OR covered by the sticky breadcrumb bar absorb wrap deltas
      // into scrollTop without shifting visible rows below them.
      const anchorScrollOffset =
        m.scrollTop > 1 ? Math.max(0, m.scrollOffset + m.padTop + m.stickyTop) : 0;

      const cur = winRef.current;
      const res = layout.applyMeasurements({
        updates,
        estimatedHeight: liveOneLine,
        scrollOffset: anchorScrollOffset,
      });
      if (!res.changed) return;

      const nextTopPad = Math.round(layout.getOffset(cur.start));
      const nextBottomPad = Math.round(Math.max(0, res.totalHeight - layout.getOffset(cur.end)));
      setSpacerHeight(topSpacerRef.current, nextTopPad);
      setSpacerHeight(bottomSpacerRef.current, nextBottomPad);
      winRef.current = {
        ...cur,
        topPad: nextTopPad,
        bottomPad: nextBottomPad,
        totalHeight: Math.round(res.totalHeight),
      };

      // Only shift scrollTop when the anchor row is mounted in the current window so DOM row
      // height deltas plus spacer deltas match `res.scrollDelta` identically.
      const anchorMounted = res.anchorIndex >= cur.start && res.anchorIndex < cur.end;
      if (anchorMounted && Math.abs(res.scrollDelta) >= 0.5) {
        if (m.isDoc) {
          window.scrollBy(0, res.scrollDelta);
        } else {
          m.scroller.scrollTop = Math.max(0, m.scroller.scrollTop + res.scrollDelta);
        }
      }

      // If rows shrank or total height shifted enough to thin our overscan buffer, extend window
      // immediately so no blank gap can ever appear.
      syncWindowFromDom({ forceImmediate: false });
    },
    [layout, syncWindowFromDom],
  );

  // Sync spacers, ResizeObserver row subscriptions, and initial row measurements before paint.
  useLayoutEffect(() => {
    const listEl = listRef.current;
    if (!virtualized || !listEl) return;

    setSpacerHeight(topSpacerRef.current, effectiveWin.topPad);
    setSpacerHeight(bottomSpacerRef.current, effectiveWin.bottomPad);

    const rowRo = rowRoRef.current;
    if (rowRo) {
      const nextObserved = new Set();
      for (const child of listEl.children) {
        if (!child.classList?.contains('vlist-item')) continue;
        nextObserved.add(child);
        if (!observedRowsRef.current.has(child)) {
          rowRo.observe(child);
        }
      }
      for (const prev of observedRowsRef.current) {
        if (!nextObserved.has(prev)) {
          rowRo.unobserve(prev);
        }
      }
      observedRowsRef.current = nextObserved;
    }

    measureMountedAndStabilize();
  }, [virtualized, effectiveWin.start, effectiveWin.end, effectiveWin.topPad, effectiveWin.bottomPad, itemKeys, resetKey, measureMountedAndStabilize]);

  // Attach scroll listener, scroller ResizeObserver (tracks dynamic viewport height AND bottom
  // padding/inset changes), and ONE shared ResizeObserver for mounted `.vlist-item` rows.
  useEffect(() => {
    const listEl = listRef.current;
    if (!virtualized || !listEl) return undefined;

    const scroller = findScrollParent(listEl);
    const isDoc =
      !scroller || scroller === document.documentElement || scroller === document.body;
    const scrollTarget = isDoc ? window : scroller;

    const onScroll = () => {
      syncWindowFromDom({ forceImmediate: false });
    };

    let rowRo = null;
    if (typeof ResizeObserver === 'function') {
      rowRo = new ResizeObserver((entries) => {
        const changedEls = [];
        for (const entry of entries) {
          if (entry.target && entry.target.isConnected) {
            changedEls.push(entry.target);
          }
        }
        if (changedEls.length > 0) {
          measureMountedAndStabilize(changedEls);
        }
      });
      rowRoRef.current = rowRo;
      observedRowsRef.current.clear();
      for (const child of listEl.children) {
        if (child.classList?.contains('vlist-item')) {
          rowRo.observe(child);
          observedRowsRef.current.add(child);
        }
      }
    }

    let scrollerRo = null;
    if (typeof ResizeObserver === 'function' && scroller) {
      scrollerRo = new ResizeObserver((entries) => {
        const m = readViewportMetrics(listEl);
        const prev = lastScrollerBoxRef.current;
        let scrollerContentH = prev.h;
        let scrollerContentW = prev.w;
        for (const entry of entries) {
          if (entry.target === scroller && entry.contentRect) {
            scrollerContentW = entry.contentRect.width;
            scrollerContentH = entry.contentRect.height;
          }
        }
        const widthChanged =
          m.listWidth > 1 &&
          lastListWidthRef.current > 1 &&
          Math.abs(m.listWidth - lastListWidthRef.current) > 1;
        if (
          !widthChanged &&
          Math.abs(scrollerContentW - prev.w) <= 0.5 &&
          Math.abs(scrollerContentH - prev.h) <= 0.5 &&
          Math.abs(m.viewportHeight - prev.clientH) <= 0.5 &&
          Math.abs(m.padBottom - prev.padBottom) <= 0.5
        ) {
          return;
        }
        lastScrollerBoxRef.current = {
          w: scrollerContentW,
          h: scrollerContentH,
          clientH: m.viewportHeight,
          padBottom: m.padBottom,
        };
        if (widthChanged) {
          measureMountedAndStabilize();
        } else {
          syncWindowFromDom({ forceImmediate: true });
        }
      });
      scrollerRo.observe(scroller);
      if (scroller !== listEl) {
        scrollerRo.observe(listEl);
      }
    }

    const onViewportResize = () => {
      syncWindowFromDom({ forceImmediate: true });
    };

    scrollTarget.addEventListener('scroll', onScroll, { passive: true });
    window.addEventListener('resize', onViewportResize, { passive: true });
    if (window.visualViewport) {
      window.visualViewport.addEventListener('resize', onViewportResize, { passive: true });
    }

    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (visible) {
        nearEndForCountRef.current = -1;
        syncWindowFromDom({ forceImmediate: false });
      }
    });

    syncWindowFromDom({ forceImmediate: false });

    return () => {
      unsubVis();
      scrollTarget.removeEventListener('scroll', onScroll);
      window.removeEventListener('resize', onViewportResize);
      if (window.visualViewport) {
        window.visualViewport.removeEventListener('resize', onViewportResize);
      }
      if (scrollerRo) scrollerRo.disconnect();
      if (rowRo) {
        rowRo.disconnect();
        rowRoRef.current = null;
        observedRowsRef.current.clear();
      }
    };
  }, [virtualized, resetKey, link, syncWindowFromDom, measureMountedAndStabilize]);

  // Re-sync window whenever new pages append to `items` or a quiet refresh completes.
  useEffect(() => {
    if (!virtualized) return;
    nearEndForCountRef.current = -1;
    syncWindowFromDom({ forceImmediate: false });
  }, [virtualized, total, refreshSeq, syncWindowFromDom]);

  // "Scroll to the item I came back from" (viewer sibling swipe close or Back from subfolder).
  useEffect(() => {
    if (!returnTarget || !returnTarget.path || returnTarget.token <= handledReturnTokenRef.current) {
      return undefined;
    }
    const listEl = listRef.current;
    if (!listEl) return undefined;
    const targetIdx = layout.indexOfKey(returnTarget.path);
    if (targetIdx < 0) return undefined;

    handledReturnTokenRef.current = returnTarget.token;
    if (typeof onReturnHandled === 'function') {
      onReturnHandled(returnTarget.token);
    }

    if (!virtualized) {
      const child = listEl.children[targetIdx];
      const anchor = child?.querySelector?.('a.row') || child;
      if (anchor && typeof anchor.scrollIntoView === 'function') {
        const m = readViewportMetrics(listEl);
        const r = anchor.getBoundingClientRect();
        const topEdge = m.scrollerTop + m.padTop + m.stickyTop;
        const bottomEdge = m.scrollerTop + m.viewportHeight - m.padBottom;
        if (!returnTarget.onlyIfOffscreen || r.top < topEdge - 1 || r.bottom > bottomEdge + 1) {
          anchor.scrollIntoView({ block: 'center', behavior: 'auto' });
        }
        if (
          !document.querySelector('.viewer, .scrim, dialog[open]') &&
          typeof anchor.focus === 'function' &&
          (!document.activeElement || document.activeElement === document.body)
        ) {
          try {
            anchor.focus({ preventScroll: true });
          } catch {
            // Ignore focus failures.
          }
        }
      }
      return undefined;
    }

    const m = readViewportMetrics(listEl);
    const targetScrollTop = layout.computeScrollTargetForIndex(targetIdx, {
      listTop: m.listTop,
      viewportHeight: m.viewportHeight,
      topInset: m.padTop + m.stickyTop,
      bottomInset: m.padBottom,
      currentScrollTop: m.scrollTop,
      onlyIfOffscreen: Boolean(returnTarget.onlyIfOffscreen),
      align: 'center',
    });

    if (targetScrollTop !== null) {
      const cur = winRef.current;
      setSpacerHeight(topSpacerRef.current, layout.getOffset(cur.start));
      setSpacerHeight(bottomSpacerRef.current, layout.getTotalHeight() - layout.getOffset(cur.end));
      if (m.isDoc) window.scrollTo(0, targetScrollTop);
      else m.scroller.scrollTop = targetScrollTop;
      syncWindowFromDom({ forceImmediate: true });
    }

    // Refine scroll once the target row has mounted and its name has laid out, and restore focus.
    let raf2 = 0;
    const raf1 = window.requestAnimationFrame(() => {
      raf2 = window.requestAnimationFrame(() => {
        const el = listRef.current;
        if (!el) return;
        const rowWrap = el.querySelector(`.vlist-item[data-vlist-index="${targetIdx}"]`);
        if (!rowWrap) return;
        const m2 = readViewportMetrics(el);
        const r = rowWrap.getBoundingClientRect();
        const topEdge = m2.scrollerTop + m2.padTop + m2.stickyTop;
        const bottomEdge = m2.scrollerTop + m2.viewportHeight - m2.padBottom;
        if (r.top < topEdge - 1 || r.bottom > bottomEdge + 1) {
          const usable = Math.max(1, bottomEdge - topEdge);
          const desiredTop = topEdge + Math.max(0, (usable - r.height) / 2);
          const adjust = r.top - desiredTop;
          if (Math.abs(adjust) >= 1) {
            if (m2.isDoc) window.scrollBy(0, adjust);
            else m2.scroller.scrollTop = Math.max(0, m2.scroller.scrollTop + adjust);
            syncWindowFromDom({ forceImmediate: true });
          }
        }
        const focusEl = rowWrap.querySelector('a.row');
        if (
          focusEl &&
          !document.querySelector('.viewer, .scrim, dialog[open]') &&
          (!document.activeElement ||
            document.activeElement === document.body ||
            el.contains(document.activeElement))
        ) {
          try {
            focusEl.focus({ preventScroll: true });
          } catch {
            // Ignore focus failures.
          }
        }
      });
    });

    return () => {
      window.cancelAnimationFrame(raf1);
      if (raf2) window.cancelAnimationFrame(raf2);
    };
  }, [returnTarget, virtualized, layout, syncWindowFromDom, total]);

  if (!virtualized) {
    return html`
      <${FileNameList} className="list" lines=${lines} containerRef=${listRef}>
        ${items.map((entry, idx) => renderRow(entry, idx, items))}
      <//>
    `;
  }

  const mounted = [];
  for (let i = effectiveWin.start; i < effectiveWin.end; i += 1) {
    const entry = items[i];
    const key = itemKeys[i];
    mounted.push(html`
      <div key=${key} class="vlist-item" data-vlist-index=${i} data-vlist-key=${key}>
        ${renderRow(entry, i, items)}
      </div>
    `);
  }

  return html`
    <${FileNameList} className="list vlist" lines=${lines} containerRef=${listRef}>
      <div
        key="__vlist_top"
        ref=${topSpacerRef}
        class="vlist-spacer"
        data-empty=${effectiveWin.topPad === 0 ? 'true' : 'false'}
        aria-hidden="true"
      />
      ${mounted}
      <div
        key="__vlist_bottom"
        ref=${bottomSpacerRef}
        class="vlist-spacer"
        data-empty=${effectiveWin.bottomPad === 0 ? 'true' : 'false'}
        aria-hidden="true"
      />
    <//>
  `;
}

function measureGridGeometry(gridEl) {
  const cs = getComputedStyle(gridEl);
  const tracks = cs.gridTemplateColumns.trim().split(/\s+/);
  // A cell is square. Only a long name in large text makes one taller, and the next may not be.
  const rowHeight = parseFloat(tracks[0]);
  return rowHeight > 1 ? { columns: tracks.length, rowHeight, rowGap: parseFloat(cs.rowGap) || 0 } : null;
}

function VirtualFileGrid({
  items,
  renderCell,
  resetKey,
  onNearEnd = null,
  returnTarget = null,
  onReturnHandled = null,
  lines = 3,
  link = null,
  refreshSeq = 0,
}) {
  const gridRef = useRef(null);
  const topSpacerRef = useRef(null);
  const bottomSpacerRef = useRef(null);
  const geomRef = useRef({ columns: 3, rowHeight: 124, rowGap: 3 });
  const nearEndForCountRef = useRef(-1);
  const handledReturnTokenRef = useRef(0);
  const onNearEndRef = useRef(onNearEnd);
  onNearEndRef.current = onNearEnd;
  const linkRef = useRef(link);
  linkRef.current = link;

  const total = items.length;
  const totalRef = useRef(total);
  totalRef.current = total;
  const lastGridWidthRef = useRef(0);
  const virtualized = total > VIRTUAL_GRID_MIN_ITEMS;

  const [win, setWin] = useState(() =>
    computeVirtualGridWindow({
      total,
      columns: 3,
      rowHeight: 124,
      rowGap: 3,
      scrollOffset: 0,
      viewportHeight: typeof window !== 'undefined' ? window.innerHeight || 720 : 720,
      overscanRows: 4,
    }),
  );

  const winRef = useRef(win);
  winRef.current = win;

  const computeFromDom = useCallback(() => {
    const gridEl = gridRef.current;
    const count = totalRef.current;
    if (!gridEl || count <= VIRTUAL_GRID_MIN_ITEMS) return;
    const geom = measureGridGeometry(gridEl) || geomRef.current;
    geomRef.current = geom;
    const m = readViewportMetrics(gridEl);
    const next = computeVirtualGridWindow({
      total: count,
      columns: geom.columns,
      rowHeight: geom.rowHeight,
      rowGap: geom.rowGap,
      scrollOffset: m.scrollOffset,
      viewportHeight: m.viewportHeight,
      overscanRows: 4,
    });

    if (typeof onNearEndRef.current === 'function' && count > 0 && isForegroundVisible(linkRef.current)) {
      const preloadMargin = Math.max(400, Math.round(m.viewportHeight * 0.75));
      if (m.scrollOffset + m.viewportHeight + preloadMargin >= next.totalHeight) {
        if (nearEndForCountRef.current !== count) {
          const triggered = onNearEndRef.current();
          if (triggered !== false) {
            nearEndForCountRef.current = count;
          }
        }
      }
    }

    const cur = winRef.current;
    if (
      next.startIndex !== cur.startIndex ||
      next.endIndex !== cur.endIndex ||
      next.topPad !== cur.topPad ||
      next.bottomPad !== cur.bottomPad
    ) {
      winRef.current = next;
      setWin(next);
    }
  }, []);

  useEffect(() => {
    nearEndForCountRef.current = -1;
  }, [resetKey]);

  const startIndex = virtualized ? Math.min(win.startIndex, total) : 0;
  const endIndex = virtualized ? Math.max(startIndex, Math.min(win.endIndex, total)) : total;

  useLayoutEffect(() => {
    if (!virtualized) return;
    setSpacerHeight(topSpacerRef.current, win.topPad);
    setSpacerHeight(bottomSpacerRef.current, win.bottomPad);
  }, [virtualized, win.topPad, win.bottomPad, startIndex, endIndex]);

  useEffect(() => {
    const gridEl = gridRef.current;
    if (!virtualized || !gridEl) return undefined;
    const scroller = findScrollParent(gridEl);
    const isDoc =
      !scroller || scroller === document.documentElement || scroller === document.body;
    const scrollTarget = isDoc ? window : scroller;

    const onUpdate = () => computeFromDom();
    scrollTarget.addEventListener('scroll', onUpdate, { passive: true });
    window.addEventListener('resize', onUpdate, { passive: true });
    let ro = null;
    if (typeof ResizeObserver === 'function') {
      ro = new ResizeObserver((entries) => {
        let relevant = false;
        for (const entry of entries) {
          if (entry.target === scroller) {
            relevant = true;
          } else if (entry.target === gridEl) {
            const w = entry.contentRect?.width ?? gridEl.clientWidth;
            if (Math.abs(w - lastGridWidthRef.current) > 0.5) {
              lastGridWidthRef.current = w;
              relevant = true;
            }
          }
        }
        if (relevant) onUpdate();
      });
      if (scroller) ro.observe(scroller);
      if (scroller !== gridEl) ro.observe(gridEl);
    }
    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (visible) {
        nearEndForCountRef.current = -1;
        computeFromDom();
      }
    });
    computeFromDom();
    return () => {
      unsubVis();
      scrollTarget.removeEventListener('scroll', onUpdate);
      window.removeEventListener('resize', onUpdate);
      if (ro) ro.disconnect();
    };
  }, [virtualized, resetKey, link, computeFromDom]);

  useEffect(() => {
    if (!virtualized) return;
    nearEndForCountRef.current = -1;
    computeFromDom();
  }, [virtualized, total, refreshSeq, computeFromDom]);

  useEffect(() => {
    if (!returnTarget || !returnTarget.path || returnTarget.token <= handledReturnTokenRef.current) {
      return;
    }
    const gridEl = gridRef.current;
    if (!gridEl) return;
    const idx = items.findIndex((e) => e?.path === returnTarget.path);
    if (idx < 0) return;
    handledReturnTokenRef.current = returnTarget.token;
    if (typeof onReturnHandled === 'function') {
      onReturnHandled(returnTarget.token);
    }
    if (!virtualized) {
      const cell = gridEl.children[idx];
      if (cell && typeof cell.scrollIntoView === 'function' && !returnTarget.onlyIfOffscreen) {
        cell.scrollIntoView({ block: 'center', behavior: 'auto' });
      }
      return;
    }
    const geom = measureGridGeometry(gridEl) || geomRef.current;
    const m = readViewportMetrics(gridEl);
    const row = Math.floor(idx / geom.columns);
    const pitch = geom.rowHeight + geom.rowGap;
    const itemTop = m.listTop + row * pitch;
    const itemBottom = itemTop + geom.rowHeight;
    const topEdge = m.scrollTop + m.padTop + m.stickyTop;
    const bottomEdge = m.scrollTop + Math.max(1, m.viewportHeight - m.padBottom);
    if (returnTarget.onlyIfOffscreen && itemTop >= topEdge - 1 && itemBottom <= bottomEdge + 1) {
      return;
    }
    const usable = Math.max(1, m.viewportHeight - m.padTop - m.stickyTop - m.padBottom);
    const targetTop = Math.max(0, Math.round(itemTop - m.padTop - m.stickyTop - Math.max(0, (usable - geom.rowHeight) / 2)));
    if (m.isDoc) window.scrollTo(0, targetTop);
    else m.scroller.scrollTop = targetTop;
    computeFromDom();
  }, [returnTarget, items, virtualized, computeFromDom]);

  if (!virtualized) {
    return html`
      <${FileNameList} className="grid" lines=${lines} containerRef=${gridRef}>
        ${items.map((entry, idx) => renderCell(entry, idx, items))}
      <//>
    `;
  }

  const cells = [];
  for (let i = startIndex; i < endIndex; i += 1) {
    cells.push(renderCell(items[i], i, items));
  }

  return html`
    <${FileNameList} className="grid vgrid" lines=${lines} containerRef=${gridRef}>
      <div
        key="__vgrid_top"
        ref=${topSpacerRef}
        class="vgrid-spacer"
        data-empty=${win.topPad === 0 ? 'true' : 'false'}
        aria-hidden="true"
      />
      ${cells}
      <div
        key="__vgrid_bottom"
        ref=${bottomSpacerRef}
        class="vgrid-spacer"
        data-empty=${win.bottomPad === 0 ? 'true' : 'false'}
        aria-hidden="true"
      />
    <//>
  `;
}

/** Letting go of a hold can click what opened under the finger, which closed it at once. */
function ignoreClickOfThisPress() {
  const swallow = (e) => {
    e.preventDefault();
    e.stopPropagation();
  };
  const release = () => window.setTimeout(() => window.removeEventListener('click', swallow, true), 50);
  window.addEventListener('click', swallow, { capture: true, once: true });
  window.addEventListener('pointerup', release, { capture: true, once: true });
  window.addEventListener('pointercancel', release, { capture: true, once: true });
}

function useItemLongPress(onTrigger, { disabled = false } = {}) {
  const timerRef = useRef(null);
  const firedRef = useRef(false);
  const originRef = useRef(null);

  const cancel = useCallback(() => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    originRef.current = null;
  }, []);

  useEffect(() => cancel, [cancel]);

  const start = useCallback(
    (e, payload) => {
      if (disabled || typeof onTrigger !== 'function') return;
      if (e && typeof e.button === 'number' && e.button !== 0) return;
      firedRef.current = false;
      originRef.current = e ? { x: e.clientX, y: e.clientY } : null;
      if (timerRef.current) clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => {
        firedRef.current = true;
        timerRef.current = null;
        originRef.current = null;
        ignoreClickOfThisPress();
        onTrigger(payload);
      }, LONG_PRESS_MS);
    },
    [disabled, onTrigger],
  );

  const move = useCallback(
    (e) => {
      if (!timerRef.current || !originRef.current || !e) return;
      const dx = e.clientX - originRef.current.x;
      const dy = e.clientY - originRef.current.y;
      if (Math.hypot(dx, dy) > LONG_PRESS_MOVE_TOLERANCE_PX) {
        cancel();
      }
    },
    [cancel],
  );

  const consumeFired = useCallback(() => {
    if (firedRef.current) {
      firedRef.current = false;
      return true;
    }
    return false;
  }, []);

  const contextMenu = useCallback(
    (e, payload) => {
      if (disabled || typeof onTrigger !== 'function') return;
      e.preventDefault();
      cancel();
      if (firedRef.current) {
        return;
      }
      onTrigger(payload, e);
    },
    [disabled, onTrigger, cancel],
  );

  return { start, move, cancel, consumeFired, contextMenu };
}

const KIND_FILTER_LABELS = {
  image: 'Pictures',
  video: 'Videos',
  audio: 'Music',
  document: 'Documents',
  text: 'Text',
  archive: 'Archives',
};

function useMachineCaps(capsStore, machine, { fallbackTools = [], fallbackAllowedSet = null, link = null, enabled = true } = {}) {
  const [rev, setRev] = useState(0);

  useEffect(() => {
    if (capsStore) {
      return capsStore.subscribe(() => setRev((n) => n + 1));
    }
    if (typeof link?.onContentSupportChange === 'function') {
      return link.onContentSupportChange(() => setRev((n) => n + 1));
    }
    return undefined;
  }, [capsStore, link]);

  useEffect(() => {
    if (!capsStore || !machine || !enabled) return;
    // Each answer redraws and runs this again, so a refusal is not asked about a second time here.
    const { status, error } = capsStore.get(machine);
    if (status !== 'known' && !(status === 'unknown' && error)) {
      capsStore.ensure(machine).catch(() => {});
    }
  }, [capsStore, machine, enabled, rev]);

  return useMemo(() => {
    if (capsStore && machine) {
      return {
        caps: capsStore.fileCapabilities(machine, { fallbackAllowedSet }),
        entry: capsStore.get(machine),
        missing: capsStore.missingFeatures(machine),
      };
    }
    return {
      caps: detectFileCapabilities({
        tools: fallbackTools,
        allowedSet: fallbackAllowedSet,
        link,
        machine: machine || null,
      }),
      entry: null,
      missing: [],
    };
  }, [capsStore, machine, fallbackTools, fallbackAllowedSet, link, rev]);
}

function buildOldFindGlob(query) {
  const trimmed = String(query || '').trim();
  if (!trimmed) return null;
  const words = trimmed.split(/\s+/).filter(Boolean);
  const longest = words.reduce((a, b) => (b.length > a.length ? b : a), trimmed);
  let pattern = '';
  for (const ch of longest) {
    const [lower, upper] = [ch.toLowerCase(), ch.toUpperCase()];
    if (lower !== upper && lower.length === 1 && upper.length === 1) {
      pattern += `[${lower}${upper}]`;
    } else if ('[]{}*?!\\'.includes(ch)) {
      pattern += `\\${ch}`;
    } else {
      pattern += ch;
    }
  }
  return `*${pattern}*`;
}

function normalizeFindEntries(rawList) {
  if (!Array.isArray(rawList)) return [];
  return rawList
    .filter((item) => item && typeof item === 'object' && item.path)
    .map((item) => (item.name ? item : { ...item, name: baseFileName(item.path) }));
}

function isMachineFilesRoot(filePath) {
  const p = String(filePath || '').trim().replace(/[/\\]+$/, '');
  if (!p || p === '~') return true;
  if (/^\/(?:home|Users)\/[^/]+$/.test(p)) return true;
  if (/^[A-Za-z]:\\Users\\[^\\]+$/i.test(p)) return true;
  if (p === '/' || /^[A-Za-z]:$/.test(p)) return true;
  return false;
}

function safeStorage() {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** Whether the row of `path` in the open folder can be seen. */
function isInView(path) {
  const box = document.querySelector(`main a[data-entry-path="${CSS.escape(path)}"]`)?.getBoundingClientRect();
  return Boolean(box) && box.bottom > 0 && box.top < window.innerHeight;
}

/** This node takes what is on another machine for a file, unless it is told. */
function favouriteKind(entry) {
  return entry.kind === 'dir' ? 'dir' : 'file';
}

function freeSpace(machine) {
  const free = primaryDisk(machine?.sys?.disks)?.disk?.available;
  return free != null ? `${formatBytes(free)} free` : '';
}

/** The quiet second line on a phone. A folder gets one only when its date is what the list is about. */
function entryDetail(entry, { technical = false, byDate = false } = {}) {
  const when = entry.mtime ? formatRelativeTime(entry.mtime) : null;
  if (technical) {
    return [
      entry.kind === 'dir' ? `dir ${entry.mode || ''}`.trim() : entry.mime || entryCategory(entry),
      entry.kind !== 'dir' && entry.size != null ? exactSize(entry.size) : null,
      when,
    ]
      .filter(Boolean)
      .join(', ');
  }
  if (entry.kind === 'dir') return byDate && when ? when : '';
  return [entry.size != null ? formatBytes(entry.size) : null, when].filter(Boolean).join(', ');
}

function exactSize(bytes) {
  const short = formatBytes(bytes);
  return short === `${bytes} B` ? short : `${short} (${bytes} B)`;
}

/** What a technical person wants next to columns that already show size and date. */
function entryTechDetail(entry) {
  return entry.kind === 'dir'
    ? `dir ${entry.mode || ''}`.trim()
    : [entry.mime || entryCategory(entry), entry.size >= 1024 ? `${entry.size} B` : null].filter(Boolean).join(', ');
}

/** Says something about a synced folder only when it is not simply up to date. */
function syncFolderSub(folder) {
  const summary = withCommas(folder.summary);
  const names = joinNames((folder.members || []).map((m) => m.machine).filter(Boolean));
  return !summary || /up to date$/i.test(summary) ? names : summary;
}

/** Sentences that arrive from a machine separate facts with a dot. Here a comma does. */
function withCommas(sentence) {
  return String(sentence || '').replaceAll(' · ', ', ');
}

// ── Batched lazy thumbnail loader hooks ──────────────────────────────────────────────────────

function isElementNearViewport(el, marginPx = 200) {
  if (!el || !el.isConnected) return false;
  const rect = el.getBoundingClientRect();
  if (!(rect.width > 0 || rect.height > 0)) return false;
  const scroller = findScrollParent(el);
  const isDoc =
    !scroller || scroller === document.documentElement || scroller === document.body;
  let top = 0;
  let bottom = typeof window !== 'undefined' ? window.innerHeight || 720 : 720;
  if (!isDoc) {
    const sr = scroller.getBoundingClientRect();
    top = Math.max(top, sr.top);
    bottom = Math.min(bottom, sr.bottom);
  }
  return rect.bottom >= top - marginPx && rect.top <= bottom + marginPx;
}

function useBatchedThumbs({
  machine,
  entries,
  link,
  capsStore = null,
  enabled,
  allowAudio = false,
  thumbCache,
  containerRef = null,
  scrollKey = null,
}) {
  const [, setTick] = useState(0);
  const queueRef = useRef(null);
  const observerRef = useRef(null);
  const mountedElsRef = useRef(new Map()); // Element -> path
  const mountedPathCountsRef = useRef(new Map()); // path -> mounted element count
  const intersectingElsRef = useRef(new Set());
  const allowAudioRef = useRef(allowAudio);
  allowAudioRef.current = allowAudio;

  const entryMap = useMemo(() => {
    const map = new Map();
    for (const e of entries || []) {
      if (e?.path && isThumbEligible(e, { allowAudio: true })) map.set(e.path, e);
    }
    return map;
  }, [entries]);
  const entryMapRef = useRef(entryMap);
  entryMapRef.current = entryMap;

  const hasIntersectingPath = useCallback((filePath) => {
    for (const el of intersectingElsRef.current) {
      if (el.isConnected && mountedElsRef.current.get(el) === filePath) return true;
    }
    return false;
  }, []);

  const requestPath = useCallback(
    (entry) => {
      if (!enabled || !machine || !entry || !isThumbEligible(entry, { allowAudio })) return;
      queueRef.current?.enqueue({
        path: entry.path,
        mtime: entry.mtime || '',
        isAudio: entryCategory(entry) === 'audio',
      });
    },
    [enabled, machine, allowAudio],
  );
  const requestPathRef = useRef(requestPath);
  requestPathRef.current = requestPath;

  useEffect(() => () => {
    mountedElsRef.current.clear();
    mountedPathCountsRef.current.clear();
    intersectingElsRef.current.clear();
  }, []);

  useEffect(() => {
    if (!enabled || !machine) {
      queueRef.current = null;
      return undefined;
    }
    const q = createThumbQueue({
      machine,
      link,
      capsStore,
      thumbCache,
      isVisible: () => isForegroundVisible(link),
      shouldKeep: (p) => mountedPathCountsRef.current.has(p),
      onUpdate: () => setTick((n) => n + 1),
    });
    queueRef.current = q;
    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (!visible) {
        q.onVisibilityChange();
        return;
      }
      // On foreground return, keep only thumbnails for mounted rows currently in view (dropping
      // anything that scrolled out while hidden) and enqueue mounted in-view rows whose
      // IntersectionObserver delivery was deferred while hidden.
      const inViewPaths = new Set();
      const staleEls = [];
      for (const [el, p] of mountedElsRef.current.entries()) {
        if (!el.isConnected) {
          staleEls.push([el, p]);
          continue;
        }
        if (isElementNearViewport(el, 200)) {
          inViewPaths.add(p);
          intersectingElsRef.current.add(el);
          const entry = entryMapRef.current.get(p);
          if (entry && isThumbEligible(entry, { allowAudio: allowAudioRef.current })) {
            requestPathRef.current(entry);
          }
        } else {
          intersectingElsRef.current.delete(el);
        }
      }
      for (const [el, p] of staleEls) {
        observerRef.current?.unobserve(el);
        intersectingElsRef.current.delete(el);
        mountedElsRef.current.delete(el);
        const nextCount = (mountedPathCountsRef.current.get(p) || 1) - 1;
        if (nextCount <= 0) mountedPathCountsRef.current.delete(p);
        else mountedPathCountsRef.current.set(p, nextCount);
      }
      if (typeof IntersectionObserver !== 'undefined') {
        q.prune(inViewPaths);
      }
      q.onVisibilityChange();
    });
    return () => {
      unsubVis();
      q.dispose();
      if (queueRef.current === q) queueRef.current = null;
    };
  }, [enabled, machine, link, capsStore, thumbCache]);

  // Re-evaluate currently intersecting rows when `entries` or `allowAudio` changes (e.g. a quiet
  // refresh updated mtime or audio-thumb capabilities arrived). Never eagerly enqueue off-screen
  // rows at the top of a scrolled virtual list.
  useEffect(() => {
    if (!enabled || !machine || !Array.isArray(entries)) return;
    if (typeof IntersectionObserver === 'undefined') {
      let count = 0;
      const scanLimit = Math.min(entries.length, 60);
      for (let i = 0; i < scanLimit; i += 1) {
        const e = entries[i];
        if (count >= 24) break;
        if (isThumbEligible(e, { allowAudio })) {
          requestPath(e);
          count += 1;
        }
      }
      return;
    }
    for (const el of intersectingElsRef.current) {
      if (!el.isConnected) continue;
      const p = mountedElsRef.current.get(el);
      const entry = p ? entryMapRef.current.get(p) : null;
      if (entry && isThumbEligible(entry, { allowAudio })) {
        requestPath(entry);
      }
    }
  }, [enabled, machine, entries, allowAudio, link, capsStore, thumbCache, requestPath]);

  useEffect(() => {
    if (!enabled || typeof IntersectionObserver === 'undefined') return undefined;
    const anchorEl =
      containerRef?.current || mountedElsRef.current.keys().next().value || null;
    const scroller = anchorEl ? findScrollParent(anchorEl) : null;
    const root =
      scroller && scroller !== document.documentElement && scroller !== document.body
        ? scroller
        : null;
    const obs = new IntersectionObserver(
      (items) => {
        for (const item of items) {
          const el = item.target;
          const p = mountedElsRef.current.get(el);
          if (!p || !el.isConnected) {
            obs.unobserve(el);
            intersectingElsRef.current.delete(el);
            continue;
          }
          if (item.isIntersecting) {
            intersectingElsRef.current.add(el);
            const entry = entryMapRef.current.get(p);
            if (entry && isThumbEligible(entry, { allowAudio })) {
              requestPath(entry);
            }
          } else {
            intersectingElsRef.current.delete(el);
            if (!hasIntersectingPath(p)) {
              queueRef.current?.dequeue(p);
            }
          }
        }
      },
      { root, rootMargin: '200px 0px' },
    );
    observerRef.current = obs;
    for (const [el, p] of Array.from(mountedElsRef.current.entries())) {
      if (el.isConnected) {
        obs.observe(el);
      } else {
        intersectingElsRef.current.delete(el);
        mountedElsRef.current.delete(el);
        const nextCount = (mountedPathCountsRef.current.get(p) || 1) - 1;
        if (nextCount <= 0) {
          mountedPathCountsRef.current.delete(p);
          queueRef.current?.dequeue(p);
        } else {
          mountedPathCountsRef.current.set(p, nextCount);
        }
      }
    }
    return () => {
      obs.disconnect();
      observerRef.current = null;
      intersectingElsRef.current.clear();
    };
  }, [enabled, allowAudio, requestPath, hasIntersectingPath, containerRef, scrollKey]);

  const registerThumb = useCallback((el, filePath) => {
    if (!el || !filePath) return undefined;
    mountedElsRef.current.set(el, filePath);
    mountedPathCountsRef.current.set(filePath, (mountedPathCountsRef.current.get(filePath) || 0) + 1);
    if (observerRef.current) {
      observerRef.current.observe(el);
    } else if (typeof IntersectionObserver === 'undefined') {
      const entry = entryMapRef.current.get(filePath);
      if (entry) requestPathRef.current(entry);
    }
    return () => {
      observerRef.current?.unobserve(el);
      intersectingElsRef.current.delete(el);
      const prevPath = mountedElsRef.current.get(el);
      mountedElsRef.current.delete(el);
      if (prevPath) {
        const nextCount = (mountedPathCountsRef.current.get(prevPath) || 1) - 1;
        if (nextCount <= 0) {
          mountedPathCountsRef.current.delete(prevPath);
          queueRef.current?.dequeue(prevPath);
        } else {
          mountedPathCountsRef.current.set(prevPath, nextCount);
        }
      }
    };
  }, []);

  const getUrl = useCallback(
    (entry) => {
      if (!enabled || !machine || !entry) return null;
      const cached = thumbCache.get(thumbCacheKey(machine, entry.path, entry.mtime || '', 128));
      return cached && !cached.failed ? cached.url : null;
    },
    [enabled, machine, thumbCache],
  );

  return { getUrl, registerThumb };
}

function useMultiMachineThumbs({ itemsByMachine, enabled, link, capsStore = null, thumbCache }) {
  const [, setTick] = useState(0);
  const [capsRev, setCapsRev] = useState(0);
  const queuesRef = useRef(new Map());

  useEffect(() => {
    if (!capsStore) return undefined;
    return capsStore.subscribe(() => setCapsRev((n) => n + 1));
  }, [capsStore]);

  useEffect(() => {
    const queues = queuesRef.current;
    const unsubVis = subscribeForegroundVisibility(link, () => {
      for (const q of queues.values()) q.onVisibilityChange();
    });
    return () => {
      unsubVis();
      for (const q of queues.values()) q.dispose();
      queues.clear();
    };
  }, [enabled, link, capsStore, thumbCache]);

  useEffect(() => {
    const queues = queuesRef.current;
    if (!enabled) {
      for (const q of queues.values()) q.dispose();
      queues.clear();
      return;
    }
    const activeMachines = new Set(itemsByMachine.keys());
    for (const [mName, q] of queues.entries()) {
      if (!activeMachines.has(mName)) {
        q.dispose();
        queues.delete(mName);
      }
    }
    for (const [mName, items] of itemsByMachine.entries()) {
      if (!items || items.length === 0) continue;
      let q = queues.get(mName);
      if (!q) {
        q = createThumbQueue({
          machine: mName,
          link,
          capsStore,
          thumbCache,
          isVisible: () => isForegroundVisible(link),
          onUpdate: () => setTick((n) => n + 1),
        });
        queues.set(mName, q);
      }
      for (const item of items) {
        q.enqueue(item);
      }
    }
  }, [itemsByMachine, enabled, link, capsStore, thumbCache, capsRev]);

  return useCallback(
    (machine, path, mtime = '') => {
      if (!enabled || !machine || !path) return null;
      const hit = thumbCache.get(thumbCacheKey(machine, path, mtime, 128));
      return hit && !hit.failed ? hit.url : null;
    },
    [enabled, thumbCache],
  );
}

// ── Thumbnail box (fixed size, zero layout shift) ────────────────────────────────────────────

/** Says that a list could not be read. What was read before stays below it. */
function UnreadListNotice({ what, error, onRetry, alone = false }) {
  return html`<${UnreadNotice}
    error=${error}
    title=${`Could not read your ${what}.`}
    hint=${plainErrorMessage(error, '')}
    className=${isSilence(error) ? 'home-away' : ''}
    onRetry=${onRetry}
    alone=${alone}
  />`;
}

/** What a thing is, at a glance: a solid folder, a picture of the file, or a tile with its kind. */
function EntryThumb({ entry, thumbUrl, registerThumb = null, starred = false }) {
  const thumbRef = useRef(null);
  const isDir = entry.kind === 'dir';
  const canThumb = !isDir && isThumbEligible(entry, { allowAudio: true });

  useLayoutEffect(() => {
    if (!canThumb || !thumbRef.current || typeof registerThumb !== 'function') return undefined;
    return registerThumb(thumbRef.current, entry.path);
  }, [canThumb, entry.path, registerThumb]);

  return html`
    <span
      class=${isDir ? 'thumb folder' : 'thumb'}
      ref=${canThumb ? thumbRef : null}
      data-kind=${entryCategory(entry)}
      data-thumb-path=${canThumb ? entry.path : undefined}
      aria-hidden="true"
    >
      ${thumbUrl
        ? html`<img src=${thumbUrl} alt="" loading="lazy" decoding="async" />`
        : html`<${KindMark} entry=${entry} />`}
      ${starred ? html`<i class="star"><${Icon} name="star" /></i>` : null}
    </span>
  `;
}

/** Pages all look alike, so a document says which kind it is in its own letters. */
function KindMark({ entry }) {
  const ext = entryIconName(entry) === 'doc' ? extensionFromName(entry.name || entry.path || '') : '';
  return ext && ext.length <= 4 ? html`<b class="kind-ext">${ext}</b>` : html`<${Icon} name=${entryIconName(entry)} />`;
}

/** The end of every row: its menu, or its tick while choosing. Both use one place, so nothing moves. */
function RowMore({ name, onOpen }) {
  return html`
    <button
      type="button"
      class="btn icon row-more"
      aria-label=${`Options for ${name}`}
      aria-haspopup="dialog"
      onClick=${onOpen}
    >
      <${Icon} name="more" />
    </button>
  `;
}

const SORT_HEADS = [
  { sort: 'name', label: 'Name', order: 'asc' },
  { sort: 'size', label: 'Size', order: 'desc' },
  { sort: 'modified', label: 'Modified', order: 'desc' },
];

// ── Search ───────────────────────────────────────────────────────────────────────────────────

/** Changes the open search in its own place: one more letter is no step to go back over. */
function changeSearch(route, patch) {
  window.history.replaceState(window.history.state, '', routeHref({ ...route, query: { ...route.query, ...patch } }));
  window.dispatchEvent(new HashChangeEvent('hashchange'));
}

/** Whose search was opened or left by typing, and when. The field that takes over goes on from there. */
let typed = { machine: undefined, at: 0 };

/**
 * The search of a folder, or of every machine: it asks while it is typed, wherever it stands.
 * `leaves`: the results are another screen with a field of its own.
 * `returns`: beside the folder list, an emptied search gives back what stood there before.
 */
function SearchField({ route, machine = null, path = null, name = null, label = null, leaves = false, returns = false, onNavigate }) {
  const open = route.view === 'search' && (route.machine || null) === machine;
  const asked = (open && route.query?.q) || '';
  const ref = useRef(null);
  useLayoutEffect(() => {
    if (typed.machine !== machine || Date.now() - typed.at > 1000 || document.activeElement !== document.body) return;
    ref.current.focus({ preventScroll: true });
    ref.current.setSelectionRange(asked.length, asked.length);
  }, [open]);

  function search(q) {
    typed = { machine, at: Date.now() };
    onNavigate(routeHref({ section: 'files', view: 'search', machine, path, query: { q } }));
    window.history.replaceState({ ...window.history.state, legionTyped: true }, '');
  }
  function change(q, composing) {
    const { kinds = [], size, changed } = route.query || {};
    if (q || composing || !returns || kinds.length || size || changed) return changeSearch(route, { q });
    typed = { machine, at: Date.now() };
    return window.history.state?.legionTyped ? window.history.back() : onNavigate(routeHref({ section: 'files', ...(machine && { view: 'folder', machine, path: route.path || '~' }) }));
  }
  const words = machine ? `Search in ${name}` : 'Search all machines';
  return html`
    <input
      ref=${ref}
      class="input plain"
      type="search"
      value=${asked}
      placeholder=${label || words}
      aria-label=${words}
      onInput=${(e) => {
        const q = e.target.value;
        if (open) change(q, e.isComposing);
        // Another field cannot go on with a letter that a keyboard is still putting together.
        else if (q.trim() && !(leaves && e.isComposing && window.matchMedia('(pointer: fine)').matches)) search(q);
      }}
      oncompositionend=${(e) => {
        if (leaves && e.target.value.trim()) search(e.target.value);
      }}
      onKeyDown=${(e) => {
        if (e.key !== 'Enter' || open) return;
        e.preventDefault();
        search(e.target.value);
      }}
    />
  `;
}

const SEARCH_KIND_CHIPS = [
  { id: 'image', label: 'Pictures' },
  { id: 'video', label: 'Videos' },
  { id: 'audio', label: 'Music' },
  { id: 'document', label: 'Documents' },
  { id: 'folder', label: 'Folders' },
];

/** What the open search is narrowed down to. */
function SearchChips({ route, caps, onMore }) {
  const { kinds = [], size, changed } = route.query || {};
  return html`
    <div class="filters" role="group" aria-label="Kind" data-no-swipe="true">
      ${SEARCH_KIND_CHIPS.map(({ id, label }) => {
        const on = kinds.includes(id);
        return html`
          <button
            key=${id}
            type="button"
            aria-pressed=${on ? 'true' : 'false'}
            onClick=${() => changeSearch(route, { kinds: on ? kinds.filter((k) => k !== id) : [...kinds, id] })}
          >
            ${label}
          </button>
        `;
      })}
      ${!caps || (caps.known && caps.hasFindFilters)
        ? html`
            <button type="button" aria-pressed=${size || changed ? 'true' : 'false'} onClick=${onMore}>More filters</button>
          `
        : null}
    </div>
  `;
}

/** In a wide window: where this is, a search of it, list or grid, and the folder's menu. */
function FolderTools({ machine, path, crumbs, inMachine, mode, search, onNavigate, onMode, onMore }) {
  // Its results go on in the same field. A new one would break off a word still being composed.
  if (!crumbs) return html`<div class="files-wide-tools">${search}</div>`;
  return html`
    <div class="files-wide-tools">
      <${FolderPath} machine=${machine} path=${path} crumbs=${crumbs} onNavigate=${onNavigate} withSelect=${false} inMachine=${inMachine} />
      ${search}
      <button
        type="button"
        class="btn icon"
        aria-label=${mode === 'grid' ? 'Show as list' : 'Show as grid'}
        onClick=${() => {
          const next = mode === 'grid' ? 'list' : 'grid';
          writeFolderViewMode(safeStorage(), machine, path, next);
          onMode(next);
        }}
      >
        <${Icon} name=${mode === 'grid' ? 'list' : 'grid'} />
      </button>
      <button type="button" class="btn icon" aria-label="More" onClick=${onMore}>
        <${Icon} name="more" />
      </button>
    </div>
  `;
}

/** Column heads over a list, the same three words as sort buttons over a grid. */
function FolderHeads({ sortPref, mode, onSort, onSelect, selecting }) {
  return html`
    <div class=${mode === 'grid' ? 'file-heads' : 'file-heads columns'} role="group" aria-label="Sort by">
      ${onSort
        ? SORT_HEADS.map((head) => {
            const active = sortPref.sort === head.sort;
            const flipped = active && sortPref.order === 'asc' ? 'desc' : 'asc';
            const order = active ? flipped : head.order;
            return html`
              <button
                key=${head.sort}
                type="button"
                class=${`file-head split-label-text col-${head.sort}`}
                aria-pressed=${active ? 'true' : 'false'}
                aria-label=${active ? `${head.label}, ${sortDescription(sortPref)}` : head.label}
                title=${`Sort ${sortDescription({ sort: head.sort, order })}`}
                data-order=${active ? sortPref.order : undefined}
                onClick=${() => onSort({ sort: head.sort, order })}
              >
                <span>${head.label}</span>
              </button>
            `;
          })
        : null}
      <${SelectSlot} onSelect=${onSelect} selecting=${selecting} />
    </div>
  `;
}

function FolderGridCell({
  entry,
  beforeName,
  afterName,
  href,
  cls,
  thumbUrl,
  selecting,
  picked,
  starred,
  registerThumb = null,
  onPointerDown,
  onPointerMove,
  onPointerUp,
  onPointerCancel,
  onContextMenu,
  onClick,
}) {
  const cellRef = useRef(null);
  const isDir = entry.kind === 'dir';
  const canThumb = !isDir && isThumbEligible(entry, { allowAudio: true });

  useLayoutEffect(() => {
    if (!canThumb || !cellRef.current || typeof registerThumb !== 'function') return undefined;
    return registerThumb(cellRef.current, entry.path);
  }, [canThumb, entry.path, registerThumb]);

  return html`
    <a
      ref=${canThumb ? cellRef : null}
      class=${cls}
      href=${href}
      aria-label=${entry.name}
      aria-description=${starred ? 'favourite' : undefined}
      title=${entry.name}
      data-thumb-path=${canThumb ? entry.path : undefined}
      data-entry-path=${entry.path}
      data-kind=${entryCategory(entry)}
      draggable=${false}
      role=${selecting ? 'checkbox' : undefined}
      aria-checked=${selecting ? String(picked) : undefined}
      onPointerDown=${onPointerDown}
      onPointerMove=${onPointerMove}
      onPointerUp=${onPointerUp}
      onPointerCancel=${onPointerCancel}
      onContextMenu=${onContextMenu}
      onClick=${onClick}
    >
      ${isDir
        ? html`
            <span class="cell-folder" aria-hidden="true"><${Icon} name="files" /></span>
            <${FileName}
              className="cell-name"
              name=${entry.name}
              before=${beforeName}
              after=${afterName}
              lines=${3}
              titleOnHover=${false}
            />
          `
        : thumbUrl
          ? html`<img src=${thumbUrl} alt=${entry.name} loading="lazy" decoding="async" />`
          : html`
              <span class="cell-icon" data-kind=${entryCategory(entry)}>
                <${KindMark} entry=${entry} />
                <${FileName}
                  className="cell-name"
                  name=${entry.name}
                  before=${beforeName}
                  after=${afterName}
                  lines=${3}
                  titleOnHover=${false}
                />
              </span>
            `}
      ${entry.duration_s != null
        ? html`<span class="len">${formatElapsed(entry.duration_s)}</span>`
        : null}
      ${starred && !selecting ? html`<span class="cell-star" role="img" aria-label="Favourite"><${Icon} name="star" /></span>` : null}
      ${selecting ? html`<span class="cell-check" aria-hidden="true"></span>` : null}
    </a>
  `;
}

// ── Files First Screen (Home) ────────────────────────────────────────────────────────────────

export function FilesHome({
  machines,
  favourites,
  syncFolders,
  recentFiles,
  caps,
  capsStore = null,
  link,
  thumbCache,
  wide,
  activeView = null,
  activeMachine,
  activeSyncId,
  wakePendingSet = null,
  onNavigate,
  onOpenFile,
  onOpenItemSheet = null,
  onOpenMissingFav = null,
  readErrors = {},
  onRetryRead = null,
}) {
  const reachableMap = useMemo(() => new Map((machines || []).map((m) => [m.name, Boolean(m.reachable)])), [machines]);
  const pinned = useMemo(() => (favourites || []).filter((f) => f.pinned), [favourites]);
  const pinnedLongPress = useItemLongPress(
    useCallback(
      (item) => {
        if (!onOpenItemSheet || !item) return;
        onOpenItemSheet(item.machine, {
          name: item.label || baseFileName(item.path),
          path: item.path,
          kind: item.kind || 'file',
          category: item.category,
        });
      },
      [onOpenItemSheet],
    ),
  );
  const hasPinned = pinned.length > 0;
  const hasSync = syncFolders.length > 0;

  const allowPinnedAudio = Boolean(capsStore || caps?.hasAudioThumb);
  const pinnedByMachine = useMemo(() => {
    const map = new Map();
    for (const p of pinned) {
      if (!isThumbEligible(p, { allowAudio: allowPinnedAudio })) continue;
      if (!map.has(p.machine)) map.set(p.machine, []);
      map.get(p.machine).push({
        path: p.path,
        mtime: '',
        isAudio: entryCategory(p) === 'audio',
      });
    }
    return map;
  }, [pinned, allowPinnedAudio]);

  // Batch-load thumbnails for pinned pictures, videos, and audio covers (up to 32 per machine call)
  // with retry backoff.
  const getPinnedThumbUrl = useMultiMachineThumbs({
    itemsByMachine: pinnedByMachine,
    enabled: Boolean((capsStore || caps?.hasThumb) && pinnedByMachine.size > 0),
    link,
    capsStore,
    thumbCache,
  });

  // What was read before stays. That its machine is silent is said at the machine, not above the places.
  const failed = [
    { what: 'favourites', known: favourites !== NONE, error: readErrors.favourites },
    { what: 'synced folders', known: syncFolders !== NONE, error: readErrors.sync },
  ].filter(({ error }) => error);
  const unread = failed.filter(({ known, error }) => !known || !isSilence(error));
  useAskAgain(unread.length === 0 ? failed[0]?.error : null, onRetryRead);
  // What comes first on the page is given a moment, so the machines below it are not pushed away.
  const isComplete = [favourites !== NONE || readErrors.favourites, syncFolders !== NONE || readErrors.sync].every(Boolean);

  return html`
    <div class=${isComplete ? 'files-home' : 'files-home late'}>
      ${unread.length > 0
        ? html`<${UnreadListNotice}
            what=${unread.map(({ what }) => what).join(' and ')}
            error=${unread[0].error}
            onRetry=${onRetryRead}
          />`
        : null}
      ${hasPinned
        ? html`
            <p class="label">Pinned</p>
            <${FileNameList} className="tiles pins" lines=${2}>
              ${pinned.map((item, idx) => {
                const label = item.label || baseFileName(item.path);
                const prevLabel = idx > 0 ? pinned[idx - 1].label || baseFileName(pinned[idx - 1].path) : null;
                const nextLabel =
                  idx + 1 < pinned.length ? pinned[idx + 1].label || baseFileName(pinned[idx + 1].path) : null;
                const hasTwin = pinned.some((o) => o !== item && o.machine === item.machine && (o.label || baseFileName(o.path)) === label);
                const missing = isFavouriteMissing(item, reachableMap);
                const where = missing ? missingReasonSubtitle(item) : hasTwin ? formatPathForDisplay(parentFilePath(item.path) || '~') : item.machine;
                const href =
                  item.kind === 'dir'
                    ? routeHref({ section: 'files', view: 'folder', machine: item.machine, path: item.path })
                    : routeHref({ section: 'files', view: 'home', viewer: { machine: item.machine, path: item.path } });
                const thumbUrl =
                  !missing && isThumbEligible(item, { allowAudio: allowPinnedAudio })
                    ? getPinnedThumbUrl(item.machine, item.path, '')
                    : null;
                return html`
                  <a
                    key=${item.id}
                    class=${missing ? 'tile missing' : 'tile'}
                    href=${href}
                    draggable=${false}
                    data-drop-machine=${item.machine}
                    data-drop-path=${item.kind === 'dir' && !missing ? item.path : undefined}
                    aria-label=${label}
                    aria-description=${where}
                    title=${label}
                    onPointerDown=${(e) => pinnedLongPress.start(e, item)}
                    onPointerMove=${pinnedLongPress.move}
                    onPointerUp=${pinnedLongPress.cancel}
                    onPointerCancel=${pinnedLongPress.cancel}
                    onContextMenu=${(e) => pinnedLongPress.contextMenu(e, item)}
                    onClick=${(e) => {
                      e.preventDefault();
                      if (pinnedLongPress.consumeFired()) return;
                      if (missing && onOpenMissingFav) {
                        onOpenMissingFav(item);
                        return;
                      }
                      if (item.kind === 'dir') {
                        onNavigate(href);
                      } else {
                        onOpenFile(item.machine, {
                          name: label,
                          path: item.path,
                          kind: 'file',
                          category: item.category,
                        });
                      }
                    }}
                  >
                    <${EntryThumb} entry=${{ ...item, name: label }} thumbUrl=${thumbUrl} />
                    <span class="row-pair">
                      <strong><${FileName} name=${label} before=${prevLabel} after=${nextLabel} lines=${2} /></strong>
                      ${missing
                        ? html`<span class="tile-where">${where}</span>`
                        : html`<span><${FileName} className="tile-where" name=${where} lines=${2} dim=${false} /></span>`}
                    </span>
                  </a>
                `;
              })}
            <//>
          `
        : null}

      ${hasSync
        ? html`
            <p class="label">Kept in sync</p>
            <${FileNameList} className="list" lines=${2}>
              ${syncFolders.map((sf, idx) => {
                const href = routeHref({ section: 'files', view: 'sync', syncId: sf.id });
                const selected = wide && activeSyncId === sf.id;
                const prevName = idx > 0 ? syncFolders[idx - 1].name : null;
                const nextName = idx + 1 < syncFolders.length ? syncFolders[idx + 1].name : null;
                return html`
                  <a
                    key=${sf.id}
                    class=${selected ? 'row selected' : 'row'}
                    href=${href}
                    aria-label=${sf.name}
                    aria-description=${syncFolderSub(sf)}
                    aria-current=${selected ? 'page' : undefined}
                    title=${sf.name}
                    onClick=${(e) => {
                      e.preventDefault();
                      onNavigate(href);
                    }}
                  >
                    <${EntryThumb} entry=${{ kind: 'dir' }} />
                    <span class="body">
                      <${FileName}
                        className="title fn-title"
                        name=${sf.name}
                        before=${prevName}
                        after=${nextName}
                        lines=${2}
                        titleOnHover=${false}
                      />
                      <span class="sub wrap">${syncFolderSub(sf)}</span>
                    </span>
                  </a>
                `;
              })}
            <//>
          `
        : null}

      <p class="label">Machines</p>
      <div class="list">
        ${machines.map((m) => {
          const href = routeHref({ section: 'files', view: 'folder', machine: m.name, path: '~' });
          const cls = ['row', isOn(m) ? '' : 'off', wide && activeMachine === m.name ? 'selected' : '']
            .filter(Boolean)
            .join(' ');
          return html`
            <a
              key=${m.name}
              class=${cls}
              href=${href}
              aria-current=${wide && activeMachine === m.name ? 'page' : undefined}
              draggable=${false}
              data-drop-machine=${m.name}
              data-drop-path=${m.reachable ? '~' : undefined}
              onClick=${(e) => {
                e.preventDefault();
                onNavigate(href);
              }}
            >
              <span class=${machineDot({ ...m, busy: false })} aria-hidden="true"></span>
              <span class="row-pair">
                <span>
                  <span class="title"><bdi>${m.name}</bdi></span>
                  ${m.isLocalComputer && m.name !== PENDING_LOCAL_MACHINE_NAME
                    ? html`<span class="sub">This computer</span>`
                    : null}
                </span>
                <span class="row-fact">${isOn(m) ? freeSpace(m) : formatMachineStateLine(m, Date.now(), { wakePending: wakePendingSet?.has(m.name) })}</span>
              </span>
            </a>
          `;
        })}
      </div>

      <div class="list files-shortcuts">
        ${[
          (caps?.hasFav || favourites.length > 0) && { view: 'favourites', label: 'Favourites', icon: 'star', count: favourites.length },
          { view: 'recent', label: 'Recent', icon: 'timer', count: recentFiles.length },
        ]
          .filter(Boolean)
          .map((place) => {
            const href = `#/files/@${place.view}`;
            const selected = wide && activeView === place.view;
            return html`
              <a
                key=${place.view}
                class=${selected ? 'row selected' : 'row'}
                href=${href}
                aria-current=${selected ? 'page' : undefined}
                onClick=${(e) => {
                  e.preventDefault();
                  onNavigate(href);
                }}
              >
                <span class="place-icon" aria-hidden="true"><${Icon} name=${place.icon} /></span>
                <span class="body"><span class="title">${place.label}</span></span>
                ${place.count > 0 ? html`<span class="row-fact">${place.count}</span>` : null}
              </a>
            `;
          })}
      </div>
    </div>
  `;
}

// ── Folder Browser ───────────────────────────────────────────────────────────────────────────

function FolderBrowser({
  machine,
  machineObj,
  unknown = false,
  path,
  link,
  caps,
  capsStore = null,
  capsEntry = null,
  missingFeatures = [],
  folderChanges = null,
  onPruneSelection = null,
  onRegisterRefresh = null,
  allowedSet,
  technical,
  deviceNoun,
  favourites,
  thumbCache,
  sortPref,
  kindFilter = '',
  onClearKindFilter = null,
  showHidden,
  selecting,
  selectedPaths,
  selectionAnchor,
  folderPositions,
  dialogOpen,
  focusedFile,
  viewModeOverride,
  onViewModeResolved,
  onEntriesChange,
  onTotalChange = null,
  onNavigateFolder,
  onOpenFile,
  onOpenItemSheet = null,
  onToggleSelect,
  onStartSelectWith,
  onEndSelect,
  onDelete,
  onReveal,
  onRename,
  onGoTo,
  onToggleStar,
  onSendTo,
  onEnsureAwake,
  wakePendingSet = null,
  onRefreshFleet,
  onNewFolder,
  onUpload,
  onGoHome,
  onOpenSearch,
  wide = false,
  hideWideChrome = false,
  inMachine = false,
  reloadToken = 0,
  returnTarget = null,
  onReturnHandled = null,
}) {
  const [resolvedPath, setResolvedPath] = useState(path || '~');
  const [rawEntries, setRawEntries] = useState([]);
  const [totalCount, setTotalCount] = useState(null);
  const [totalExact, setTotalExact] = useState(true);
  const [hasMorePages, setHasMorePages] = useState(false);
  const [oldTruncated, setOldTruncated] = useState(false);
  const [serverSorted, setServerSorted] = useState(false);
  const [serverFilteredKind, setServerFilteredKind] = useState(false);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [pageError, setPageError] = useState(null);
  const [renderLimit, setRenderLimit] = useState(RENDER_STEP);
  const [quietRefreshSeq, setQuietRefreshSeq] = useState(0);
  const [refreshFailures, setRefreshFailures] = useState(0);
  const [error, setError] = useState(null);
  const [nearestParent, setNearestParent] = useState(null);
  const [justAddedPaths, setJustAddedPaths] = useState(() => new Set());

  const browserRootRef = useRef(null);
  const pagerRef = useRef(null);
  const loadingMoreRef = useRef(false);
  const quietFetchCountRef = useRef(0);
  const justAddedTimerRef = useRef(null);
  const abortRef = useRef(null);
  const offsetRef = useRef(0);
  const lastLoadRef = useRef(null);
  const loadedAtRef = useRef(null);
  const rawEntriesRef = useRef(rawEntries);
  rawEntriesRef.current = rawEntries;
  const resolvedPathRef = useRef(resolvedPath);
  resolvedPathRef.current = resolvedPath;
  const coalescedRef = useRef(null);

  const favPathSet = useMemo(() => {
    const s = new Set();
    for (const f of favourites || []) {
      if (f.machine === machine) s.add(f.path);
    }
    return s;
  }, [favourites, machine]);

  const reachable = machineObj ? machineObj.reachable : true;
  const isWaking = Boolean(machine && wakePendingSet?.has(machine));

  const propsRef = useRef(null);
  propsRef.current = {
    machine,
    path: path || '~',
    reachable,
    showHidden,
    sortPref,
    kindFilter: kindFilter || '',
    caps,
    capsStore,
    link,
    allowedSet,
    folderChanges,
    onPruneSelection,
    onRefreshFleet,
    reloadToken,
  };

  useEffect(() => () => {
    abortRef.current?.abort();
    if (justAddedTimerRef.current) {
      clearTimeout(justAddedTimerRef.current);
      justAddedTimerRef.current = null;
    }
  }, []);

  const runDirectoryFetch = useCallback(async ({ quiet = false, highlightNew = false, signal = null } = {}) => {
    const p = propsRef.current;
    if (!p.machine || !p.reachable) return;
    const reqPath = p.path || '~';
    const queryKey = JSON.stringify({
      showHidden: Boolean(p.showHidden),
      sort: p.sortPref.sort,
      order: p.sortPref.order,
      kind: p.kindFilter,
    });

    let ctrl = null;
    let activeSignal = signal;
    if (!activeSignal) {
      if (abortRef.current) abortRef.current.abort();
      ctrl = new AbortController();
      abortRef.current = ctrl;
      activeSignal = ctrl.signal;
    }

    if (quiet) {
      quietFetchCountRef.current += 1;
    } else {
      // If this is cut short, nothing of what was there before counts as loaded.
      lastLoadRef.current = null;
      loadingMoreRef.current = false;
      setLoadingMore(false);
      setPageError(null);
      setLoading(true);
      setError(null);
      setRefreshFailures(0);
      setRenderLimit(RENDER_STEP);
      setOldTruncated(false);
      offsetRef.current = 0;
    }

    let releasedQuietCount = false;
    const releaseQuietCount = () => {
      if (quiet && !releasedQuietCount) {
        releasedQuietCount = true;
        quietFetchCountRef.current = Math.max(0, quietFetchCountRef.current - 1);
      }
    };

    try {
      if (p.capsStore && !p.capsStore.isKnown(p.machine)) {
        await p.capsStore.ensure(p.machine, { signal: activeSignal });
      }
      if (activeSignal.aborted) return;

      const liveCaps = p.capsStore
        ? p.capsStore.fileCapabilities(p.machine, { fallbackAllowedSet: p.allowedSet })
        : p.caps;

      const quietRefreshTarget =
        quiet && liveCaps?.hasListOffset && rawEntriesRef.current.length > PAGE_SIZE
          ? rawEntriesRef.current.length
          : 0;

      const reqArgs = {
        path: reqPath,
        depth: 1,
        hidden: p.showHidden,
        limit: liveCaps?.hasListOffset
          ? Math.min(5000, Math.max(PAGE_SIZE, quietRefreshTarget))
          : 500,
      };
      if (liveCaps?.hasListSort) {
        reqArgs.sort = p.sortPref.sort;
        reqArgs.order = p.sortPref.order;
      }
      if (liveCaps?.hasListCategories && p.kindFilter) {
        reqArgs.categories = [p.kindFilter];
      }
      if (liveCaps?.hasListOffset) {
        reqArgs.offset = 0;
      }

      const fetchPage = async (args) => {
        if (p.capsStore) {
          const outcome = await p.capsStore.call('fs.list', args, {
            on: p.machine,
            optional: ['sort', 'order', 'categories', 'offset'],
            signal: activeSignal,
            onDrop(sentArgs, droppedList) {
              if (droppedList.includes('offset')) {
                sentArgs.limit = 500;
              }
            },
          });
          return outcome;
        }
        const value = await p.link.call('fs.list', args, { on: p.machine, signal: activeSignal });
        return { value, dropped: [] };
      };

      const firstOutcome = await fetchPage(reqArgs);
      let res = firstOutcome.value;
      const dropped = firstOutcome.dropped;
      if (activeSignal.aborted) return;

      const usedServerSort = Boolean(
        liveCaps?.hasListSort && !dropped.includes('sort') && !dropped.includes('order'),
      );
      const usedServerCategories = Boolean(
        liveCaps?.hasListCategories && p.kindFilter && !dropped.includes('categories'),
      );
      const usedServerOffset = Boolean(liveCaps?.hasListOffset && !dropped.includes('offset'));

      const actualPath = res?.path || reqPath;
      const firstList = Array.isArray(res?.entries) ? res.entries : [];
      let list = firstList;
      let lastRes = res;

      // If a quiet refresh of a scrolled-down folder hit the server's 1 MiB single-reply cap
      // before covering the already-loaded window, pull the remaining slice so rows and scroll
      // position stay intact.
      if (
        quietRefreshTarget > 0 &&
        usedServerOffset &&
        lastRes?.truncated &&
        list.length > 0 &&
        list.length < quietRefreshTarget
      ) {
        const seen = new Set(list.map((e) => e.path));
        list = [...list];
        while (lastRes?.truncated && list.length < quietRefreshTarget) {
          const nextArgs = {
            ...reqArgs,
            offset: list.length,
            limit: Math.min(5000, quietRefreshTarget - list.length),
          };
          const nextOutcome = await fetchPage(nextArgs);
          if (activeSignal.aborted) return;
          lastRes = nextOutcome.value;
          const more = Array.isArray(lastRes?.entries) ? lastRes.entries : [];
          if (more.length === 0) break;
          for (const e of more) {
            if (!seen.has(e.path)) {
              seen.add(e.path);
              list.push(e);
            }
          }
        }
      }

      const nowMs = Date.now();

      if (p.folderChanges) {
        if (reqPath === '~' && actualPath && actualPath !== '~') {
          p.folderChanges.registerHome(p.machine, actualPath);
        }
        p.folderChanges.markLoaded(p.machine, actualPath, nowMs);
        if (actualPath !== reqPath) {
          p.folderChanges.markLoaded(p.machine, reqPath, nowMs);
        }
      }

      if (quiet) {
        const prevPaths = new Set((rawEntriesRef.current || []).map((e) => e.path));
        if (highlightNew && prevPaths.size > 0) {
          const added = new Set();
          for (const entry of list) {
            if (entry?.path && !prevPaths.has(entry.path)) {
              added.add(entry.path);
            }
          }
          if (added.size > 0) {
            setJustAddedPaths(added);
            if (justAddedTimerRef.current) clearTimeout(justAddedTimerRef.current);
            justAddedTimerRef.current = window.setTimeout(() => {
              justAddedTimerRef.current = null;
              setJustAddedPaths(new Set());
            }, 1500);
          }
        }
        if (typeof p.onPruneSelection === 'function') {
          p.onPruneSelection(new Set(list.map((e) => e.path)));
        }
        setError(null);
      }

      const nextTotalCount = typeof lastRes?.total === 'number' ? lastRes.total : list.length;
      // An older node does not say how many there are, only that there are more.
      const nextTotalExact = typeof lastRes?.total === 'number' ? lastRes.total_exact !== false : !lastRes?.truncated;
      const nextHasMorePages = Boolean(lastRes?.truncated && usedServerOffset);
      const nextOldTruncated = Boolean(lastRes?.truncated && !usedServerOffset);

      lastLoadRef.current = {
        machine: p.machine,
        path: reqPath,
        showHidden: p.showHidden,
        reloadToken: p.reloadToken,
        sort: p.sortPref.sort,
        order: p.sortPref.order,
        kind: p.kindFilter,
        usedServerSort,
        usedServerCategories,
        partial: nextHasMorePages,
      };
      loadedAtRef.current = nowMs;

      releaseQuietCount();
      setRefreshFailures(0);
      setResolvedPath(actualPath);
      setRawEntries(list);
      setTotalCount(nextTotalCount);
      setTotalExact(nextTotalExact);
      setServerSorted(usedServerSort);
      setServerFilteredKind(usedServerCategories);
      setHasMorePages(nextHasMorePages);
      setPageError(null);
      setOldTruncated(nextOldTruncated);
      offsetRef.current = list.length;
      setLoading(false);
      if (quiet) {
        setQuietRefreshSeq((n) => n + 1);
      }

      if (p.folderChanges) {
        const cacheSnap = {
          queryKey,
          loadedAt: nowMs,
          resolvedPath: actualPath,
          rawEntries: list,
          totalCount: nextTotalCount,
          totalExact: nextTotalExact,
          hasMorePages: nextHasMorePages,
          oldTruncated: nextOldTruncated,
          serverSorted: usedServerSort,
          serverFilteredKind: usedServerCategories,
        };
        p.folderChanges.setCached(p.machine, actualPath, cacheSnap);
        if (actualPath !== reqPath) {
          p.folderChanges.setCached(p.machine, reqPath, cacheSnap);
        }
      }
    } catch (err) {
      if (activeSignal.aborted) return;
      // A missed refresh does not invalidate this folder. Never retain a denied or missing listing.
      if (quiet && lastLoadRef.current && ['timeout', 'busy', 'unreachable'].includes(err?.code)) {
        // One that was waited for this long is no blip.
        setRefreshFailures((n) => n + (err.code === 'timeout' ? 2 : 1));
        return;
      }
      lastLoadRef.current = null;
      setRefreshFailures(0);
      p.folderChanges?.deleteCached(p.machine, reqPath);
      setError(err);
      setLoading(false);
      if (!quiet) setResolvedPath(reqPath);
      // The list of machines may not have noticed yet.
      if (err?.code === 'unreachable') p.onRefreshFleet?.({ background: true, forceOffline: true });
    } finally {
      releaseQuietCount();
    }
  }, []);

  // Load initial page of directory (restoring cached snapshot when available and refetching
  // quietly if stale) and set up a non-overlapping coalesced refecher for live announcements.
  useEffect(() => {
    const reqPath = path || '~';
    if (coalescedRef.current) {
      coalescedRef.current.cancel();
      coalescedRef.current = null;
    }

    if (!machine || !reachable) {
      lastLoadRef.current = null;
      loadedAtRef.current = null;
      loadingMoreRef.current = false;
      setLoadingMore(false);
      setLoading(false);
      setRawEntries([]);
      setOldTruncated(false);
      return undefined;
    }

    // What ran for the last choice was stopped with it. The next page needs a signal of its own.
    if (abortRef.current?.signal.aborted) abortRef.current = new AbortController();

    const prev = lastLoadRef.current;
    let changesKind = false;
    const sameDir =
      prev &&
      prev.machine === machine &&
      prev.path === reqPath &&
      prev.showHidden === showHidden &&
      prev.reloadToken === reloadToken;
    const queryKey = JSON.stringify({
      showHidden: Boolean(showHidden),
      sort: sortPref.sort,
      order: sortPref.order,
      kind: kindFilter || '',
    });

    const runner = createCoalescedRefetch((opts) =>
      runDirectoryFetch({ quiet: true, highlightNew: opts?.highlightNew !== false }),
    );
    coalescedRef.current = runner;

    if (sameDir) {
      const sortChanged = prev.sort !== sortPref.sort || prev.order !== sortPref.order;
      const kindChanged = prev.kind !== (kindFilter || '');
      // The next page counts on from this one, so both have to be in the same order and of one kind.
      const needsServerForSort = sortChanged && (prev.usedServerSort || prev.partial);
      changesKind = kindChanged && (prev.usedServerCategories || prev.partial);
      if (!needsServerForSort && !changesKind) {
        return () => {
          runner.cancel();
        };
      }
    }

    // Switching directories: check cache first so back navigation paints instantly, then
    // quietly refetch if anything changed while off-screen or data is older than 10s.
    const switchingDir = !prev || prev.machine !== machine || prev.path !== reqPath;
    if (switchingDir) {
      setJustAddedPaths(new Set());
      setResolvedPath(reqPath);
      const cached = folderChanges ? folderChanges.getCached(machine, reqPath) : null;
      if (cached && cached.queryKey === queryKey) {
        setResolvedPath(cached.resolvedPath || reqPath);
        // A stale cache can trigger a refresh before the next render. Preserve
        // all loaded pages so it cannot discard the row we are restoring.
        rawEntriesRef.current = cached.rawEntries || [];
        setRawEntries(rawEntriesRef.current);
        setTotalCount(cached.totalCount);
        setTotalExact(cached.totalExact);
        setServerSorted(cached.serverSorted);
        setServerFilteredKind(cached.serverFilteredKind);
        setHasMorePages(cached.hasMorePages);
        setOldTruncated(cached.oldTruncated);
        const cachedCount = rawEntriesRef.current.length;
        setRenderLimit(cachedCount > PAGE_SIZE ? cachedCount : RENDER_STEP);
        setError(null);
        setLoading(false);
        offsetRef.current = cachedCount;
        loadedAtRef.current = cached.loadedAt;
        lastLoadRef.current = {
          machine,
          path: reqPath,
          showHidden,
          reloadToken,
          sort: sortPref.sort,
          order: sortPref.order,
          kind: kindFilter || '',
          usedServerSort: cached.serverSorted,
          usedServerCategories: cached.serverFilteredKind,
          partial: cached.hasMorePages,
        };
        const stale = folderChanges.isStale(machine, cached.resolvedPath || reqPath, {
          loadedAt: cached.loadedAt,
          maxAgeMs: STALE_AFTER_MS,
        });
        if (stale) {
          runner.trigger({ highlightNew: false });
        }
        return () => {
          runner.cancel();
        };
      }
    }

    if (abortRef.current) abortRef.current.abort();
    const ctrl = new AbortController();
    abortRef.current = ctrl;

    // Rows of one kind say nothing about another, so they do not stay while that one loads.
    const quietReload = Boolean(!changesKind && prev && prev.machine === machine && prev.path === reqPath && rawEntriesRef.current.length > 0);
    runDirectoryFetch({ quiet: quietReload, highlightNew: quietReload, signal: ctrl.signal });

    return () => {
      ctrl.abort();
      runner.cancel();
    };
  }, [machine, path, reachable, showHidden, sortPref.sort, sortPref.order, kindFilter, reloadToken, folderChanges, runDirectoryFetch]);

  // Subscribe to live folder change announcements for this folder (both requested and resolved paths).
  useEffect(() => {
    if (!folderChanges || !machine || !reachable) return undefined;
    const reqPath = path || '~';
    const onChanged = ({ removedPaths }) => {
      // A slow listing must not leave a confirmed deletion under the keyboard or pointer.
      if (removedPaths?.size) {
        const previous = rawEntriesRef.current;
        const remaining = previous.filter(entry => !removedPaths.has(entry.path));
        const count = previous.length - remaining.length;
        if (count) {
          abortRef.current?.abort();
          rawEntriesRef.current = remaining;
          setRawEntries(remaining);
          setTotalCount(total => total == null ? null : Math.max(0, total - count));
          offsetRef.current = Math.max(0, offsetRef.current - count);
        }
      }
      if (!isForegroundVisible(link)) return;
      coalescedRef.current?.trigger({ highlightNew: true });
    };
    const unsubs = [folderChanges.subscribe(machine, reqPath, onChanged)];
    if (resolvedPath && resolvedPath !== reqPath) {
      unsubs.push(folderChanges.subscribe(machine, resolvedPath, onChanged));
    }
    return () => {
      for (const u of unsubs) u();
    };
  }, [folderChanges, machine, path, resolvedPath, reachable, link]);

  // At once after the first failures, then ever less often.
  useAskAgain(refreshFailures > 2 ? {} : null, () => coalescedRef.current?.trigger({ highlightNew: false }));
  useEffect(() => {
    if (!reachable || !refreshFailures || refreshFailures > 2) return;
    const timer = setTimeout(() => {
      if (isForegroundVisible(link)) coalescedRef.current?.trigger({ highlightNew: false });
    }, refreshFailures === 1 ? 1000 : 4000);
    return () => clearTimeout(timer);
  }, [reachable, refreshFailures, link]);

  // Refetch quietly for external changes when returning to foreground/focus if older than 10s.
  useEffect(() => {
    if (!machine || !reachable) return undefined;
    let lastCheckedAt = -Infinity;
    const checkStaleOnVisible = () => {
      if (!isForegroundVisible(link)) return;
      const now = Date.now();
      if (now - lastCheckedAt < 1500) return;
      const loadedAt = loadedAtRef.current;
      if (typeof loadedAt !== 'number') return;
      const targetPath = resolvedPathRef.current || path || '~';
      const stale = folderChanges
        ? folderChanges.isStale(machine, targetPath, { loadedAt, maxAgeMs: STALE_AFTER_MS })
        : now - loadedAt > STALE_AFTER_MS;
      if (stale) {
        lastCheckedAt = now;
        coalescedRef.current?.trigger({ highlightNew: false });
      }
    };
    const unsubResume =
      typeof link?.onAppResume === 'function' ? link.onAppResume(checkStaleOnVisible) : () => {};
    document.addEventListener('visibilitychange', checkStaleOnVisible);
    window.addEventListener('focus', checkStaleOnVisible);
    return () => {
      unsubResume();
      document.removeEventListener('visibilitychange', checkStaleOnVisible);
      window.removeEventListener('focus', checkStaleOnVisible);
    };
  }, [folderChanges, machine, path, reachable, link]);

  // Register this folder's quiet refetch with the shell's pull-to-refresh container.
  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(async () => {
      if (!propsRef.current.reachable) {
        await propsRef.current.onRefreshFleet?.({ forceOffline: true });
        return;
      }
      if (coalescedRef.current) {
        await coalescedRef.current.trigger({ highlightNew: true });
      } else {
        await runDirectoryFetch({ quiet: true, highlightNew: true });
      }
    });
  }, [onRegisterRefresh, runDirectoryFetch, machine, path, reachable]);

  const loadNextPage = useCallback(
    ({ manual = false } = {}) => {
      if (
        loadingMoreRef.current ||
        loadingMore ||
        quietFetchCountRef.current > 0 ||
        !hasMorePages ||
        !caps?.hasListOffset
      ) {
        return false;
      }
      // After a failure only the person asks again. The end of the list is still in view, and
      // would send the same request over and over.
      if (!manual && (pageError || !isForegroundVisible(link))) return false;
      loadingMoreRef.current = true;
      setLoadingMore(true);
      setPageError(null);
      const reqArgs = {
        path: resolvedPath,
        depth: 1,
        hidden: showHidden,
        limit: NEXT_PAGE_SIZE,
        offset: offsetRef.current,
      };
      if (caps?.hasListSort) {
        reqArgs.sort = sortPref.sort;
        reqArgs.order = sortPref.order;
      }
      if (caps?.hasListCategories && kindFilter) {
        reqArgs.categories = [kindFilter];
      }
      const request = abortRef.current;
      const nextPromise = capsStore
        ? capsStore
            .call('fs.list', reqArgs, {
              on: machine,
              optional: ['sort', 'order', 'categories'],
              signal: abortRef.current?.signal,
            })
            .then((r) => r.value)
        : link.call('fs.list', reqArgs, { on: machine, signal: abortRef.current?.signal });
      nextPromise
        .then((res) => {
          if (request !== abortRef.current || request?.signal.aborted) {
            loadingMoreRef.current = false;
            setLoadingMore(false);
            return;
          }
          const more = Array.isArray(res?.entries) ? res.entries : [];
          let mergedList = null;
          setRawEntries((prev) => {
            const seen = new Set(prev.map((e) => e.path));
            const merged = [...prev];
            for (const e of more) {
              if (!seen.has(e.path)) merged.push(e);
            }
            mergedList = merged;
            return merged;
          });
          offsetRef.current += more.length;
          const nextHasMore = Boolean(res?.truncated && more.length > 0);
          setHasMorePages(nextHasMore);
          // The folder changed since the page before, so the two may not fit together.
          if (typeof res?.total === 'number' && res.total !== totalCount) {
            setTotalCount(res.total);
            if (mergedList) rawEntriesRef.current = mergedList;
            coalescedRef.current?.trigger({ highlightNew: false });
          }
          setRenderLimit((n) =>
            Math.max(n + RENDER_STEP, mergedList ? mergedList.length : 0, offsetRef.current),
          );
          loadingMoreRef.current = false;
          setLoadingMore(false);
          if (folderChanges && mergedList) {
            const prevSnap =
              folderChanges.getCached(machine, resolvedPath) ||
              folderChanges.getCached(machine, path || '~');
            if (prevSnap) {
              const updatedSnap = {
                ...prevSnap,
                rawEntries: mergedList,
                hasMorePages: nextHasMore,
              };
              folderChanges.setCached(machine, resolvedPath, updatedSnap);
              const reqPath = path || '~';
              if (resolvedPath !== reqPath) {
                folderChanges.setCached(machine, reqPath, updatedSnap);
              }
            }
          }
        })
        .catch((err) => {
          loadingMoreRef.current = false;
          setLoadingMore(false);
          if (request === abortRef.current && !request?.signal.aborted) setPageError(err);
        });
      return true;
    },
    [loadingMore, pageError, hasMorePages, totalCount, caps?.hasListOffset, caps?.hasListSort, caps?.hasListCategories, resolvedPath, path, showHidden, sortPref.sort, sortPref.order, kindFilter, capsStore, folderChanges, link, machine],
  );

  // Client-side filter & sort guarantees consistent behavior on older nodes too.
  const entries = useMemo(() => {
    if (!reachable || loading || error) return [];
    const applyCats = Boolean(kindFilter) && !serverFilteredKind;
    const filtered = filterEntries(rawEntries, {
      hidden: showHidden,
      categories: applyCats ? [kindFilter] : [],
      keepDirs: true,
    });
    return serverSorted ? filtered : sortEntries(filtered, sortPref);
  }, [reachable, loading, error, rawEntries, showHidden, kindFilter, serverFilteredKind, serverSorted, sortPref]);

  useLayoutEffect(() => {
    if (onEntriesChange) onEntriesChange(entries, resolvedPath, loading && reachable && !error);
  }, [entries, resolvedPath, loading, reachable, error]);

  const partial = hasMorePages || oldTruncated;
  // An older node counts every kind, and the one chosen is picked out here.
  const total = kindFilter && !serverFilteredKind ? (partial ? null : entries.length) : totalCount;
  useEffect(() => {
    if (typeof onTotalChange === 'function') {
      onTotalChange({
        totalCount: reachable && !error ? total : null,
        totalExact,
        partial,
        resolvedPath,
      });
    }
  }, [onTotalChange, total, totalExact, partial, resolvedPath, reachable, error]);

  const savedMode = readFolderViewMode(safeStorage(), machine, resolvedPath);
  const effectiveMode = viewModeOverride || savedMode || (shouldDefaultToGrid(rawEntries) ? 'grid' : 'list');

  // The folder and its dock must show the same mode on the first frame after loading.
  useLayoutEffect(() => {
    if (onViewModeResolved) onViewModeResolved(effectiveMode, resolvedPath);
  }, [effectiveMode, resolvedPath]);

  const { ordered, grid, rows } = useMemo(() => folderOrder(entries, effectiveMode), [entries, effectiveMode]);
  const visibleEntries = useMemo(() => ordered.slice(0, renderLimit), [ordered, renderLimit]);
  const hasMoreToRender = visibleEntries.length < entries.length;

  // Back and Forward revisit a history entry. Jump and Go to folder start a new one,
  // even when the path matches. Wait for the listing before restoring its own pane.
  const visit = useRef(null);
  useLayoutEffect(() => {
    if (!folderPositions || !browserRootRef.current) return;
    const pane = findScrollParent(browserRootRef.current);
    const id = history.state?.legionFolder ?? performance.now();
    if (!history.state?.legionFolder) {
      try {
        history.replaceState({ ...history.state, legionFolder: id }, '');
      } catch {
        // Embedded browsers can disable history updates.
      }
    }
    const saved = folderPositions.get(id);
    const position = saved?.machine === machine && saved.path === path ? saved : { machine, path, top: 0 };
    visit.current = { pane, position };
    pane.scrollTop = 0;
    folderPositions.set(id, position);
    if (folderPositions.size > 100) folderPositions.delete(folderPositions.keys().next().value);
    const save = () => {
      if (visit.current) return;
      position.top = pane.scrollTop;
      // Don't jump back to an old selection after scrolling it out of view and rotating.
      const row = document.activeElement;
      if (row?.dataset.entryPath && focusedFile.current === row.dataset.entryPath && pane.contains(row)) {
        const bounds = pane.getBoundingClientRect();
        const rect = row.getBoundingClientRect();
        if (rect.bottom <= bounds.top || rect.top >= bounds.bottom) focusedFile.current = null;
      }
    };
    pane.addEventListener('scroll', save);
    return () => {
      position.cursor = focusedFile.current;
      pane.removeEventListener('scroll', save);
    };
  }, [folderPositions, machine, path, reachable]);

  useLayoutEffect(() => {
    const loaded = lastLoadRef.current;
    if (!visit.current || loading || loaded?.machine !== machine || loaded.path !== path) return;
    const { pane, position } = visit.current;
    visit.current = null;
    pane.scrollTop = position.top;
    if (position.cursor && entries.some(item => item.path === position.cursor)) {
      focusedFile.current = position.cursor;
      requestAnimationFrame(() => restoreCursor(true));
    } else if (document.activeElement === document.body) {
      // Tab goes on from here, not from the top of the page. The folder's own keys need nothing focused.
      pane.tabIndex = -1;
      pane.focus({ preventScroll: true });
      pane.blur();
    }
  }, [machine, path, loading, entries]);

  function restoreCursor(returning = false) {
    if (!focusedFile?.current) return;
    if (document.activeElement !== document.body && !(returning && document.activeElement.matches('.nav a:not([aria-current]), .top .back'))) return;
    browserRootRef.current?.querySelector(`a[data-entry-path="${CSS.escape(focusedFile.current)}"]`)?.focus({ preventScroll: true });
  }

  useLayoutEffect(() => {
    if ((!reachable || error) && selecting && !dialogOpen) onEndSelect?.();
  }, [reachable, error, selecting, dialogOpen]);

  useLayoutEffect(() => {
    if (!error && !refreshFailures) restoreCursor();
    const row = document.activeElement;
    if (refreshFailures > 1 && row?.matches('a[data-entry-path]') && browserRootRef.current?.contains(row)) {
      row.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    }
  }, [refreshFailures > 1, dialogOpen]);

  const activeReturnTarget = useMemo(() => {
    if (!returnTarget || !returnTarget.path) return null;
    if (returnTarget.machine && returnTarget.machine !== machine) return null;
    return returnTarget;
  }, [returnTarget, machine]);

  // If returning to an entry that is already loaded in `entries` beyond `renderLimit`, reveal it
  // immediately so the virtual list can scroll straight to it.
  useEffect(() => {
    if (!activeReturnTarget?.path || entries.length === 0) return;
    const idx = ordered.findIndex((e) => e?.path === activeReturnTarget.path);
    if (idx >= renderLimit) {
      setRenderLimit((n) => Math.max(n, idx + 1));
    }
    if (activeReturnTarget.focus && idx >= 0 && idx < renderLimit) {
      window.requestAnimationFrame(() => {
        const root = browserRootRef.current;
        if (!root || document.querySelector('.viewer, .scrim, dialog[open]')) return;
        // A keypress may have moved focus since the dialog closed or the layout switched.
        if (document.activeElement !== document.body && (activeReturnTarget.restoreOnly || !root.contains(document.activeElement))) return;
        const target = activeReturnTarget.path;
        const row = root.querySelector(`a[data-entry-path="${CSS.escape(target)}"]`);
        if (row) row.focus({ preventScroll: true });
        // A page may arrive between scrolling and mounting. New grid cells push the
        // "Other files" rows down, so repeat the jump once using the updated layout.
        else if (!activeReturnTarget.retried) onReveal?.(target, true);
      });
    }
  }, [activeReturnTarget, ordered, renderLimit]);

  // A path that was typed can be one of a file.
  const isFile = error?.code === 'invalid_args' && /is not a directory\.$/.test(error.message || '');

  // When a folder route returns not_found on a reachable machine, walk up up to 6 ancestors
  // with fs.stat to offer the nearest existing parent folder.
  useEffect(() => {
    if (!isFileNotFoundError(error) || !reachable || !machine) {
      setNearestParent(null);
      return undefined;
    }
    let cancelled = false;
    const startPath = path || '~';
    findNearestExistingParent(link, machine, startPath).then((found) => {
      if (!cancelled) {
        setNearestParent(found || '~');
      }
    });
    return () => {
      cancelled = true;
    };
  }, [error?.code, reachable, machine, path, link]);

  const handleNearEnd = useCallback(() => {
    if (!isForegroundVisible(link)) return false;
    if (hasMoreToRender) {
      setRenderLimit((n) => Math.max(n + RENDER_STEP, entries.length));
      return true;
    }
    if (hasMorePages) {
      return loadNextPage();
    }
    return false;
  }, [link, hasMoreToRender, hasMorePages, entries.length, loadNextPage]);

  // Auto-advance incremental slice or fetch next offset page when sentinel scrolls into view.
  useEffect(() => {
    const el = pagerRef.current;
    if (!el || typeof IntersectionObserver === 'undefined') return undefined;
    const scroller = findScrollParent(el);
    const root =
      scroller && scroller !== document.documentElement && scroller !== document.body
        ? scroller
        : null;
    let isIntersecting = false;
    const obs = new IntersectionObserver(
      (hits) => {
        isIntersecting = hits.some((h) => h.isIntersecting);
        if (!isIntersecting) return;
        handleNearEnd();
      },
      { root, rootMargin: '360px 0px' },
    );
    obs.observe(el);
    const unsubVis = subscribeForegroundVisibility(link, ({ visible }) => {
      if (visible && isIntersecting) {
        handleNearEnd();
      }
    });
    return () => {
      unsubVis();
      obs.disconnect();
    };
  }, [link, handleNearEnd, quietRefreshSeq]);

  const selectEntry = useFolderNavigation({
    root: browserRootRef, machine, path: resolvedPath, ordered, grid, selecting, selectedPaths, selectionAnchor,
    focusedFile,
    onSelect: reachable && !error && !loading ? onStartSelectWith : null,
    onToggle: onToggleSelect,
    onCancel: onEndSelect,
    onReveal,
    onNavigate: onNavigateFolder,
    onRename: caps?.hasMove && onRename,
    onNewFolder: caps?.hasMkdir && onNewFolder,
    onGoTo,
    onDelete: caps?.hasRemove && onDelete,
  });
  const entryLongPress = useItemLongPress((entry, contextMenu) => {
    if (selecting) {
      // Only a hold extends a touch range. Right-click must leave the selection intact.
      if (!contextMenu || contextMenu.pointerType === 'touch') selectEntry(entry.path, true, true);
    } else if (onOpenItemSheet) onOpenItemSheet(machine, entry, { canSelect: Boolean(onStartSelectWith) });
    else onStartSelectWith?.(entry.path);
  });

  const { getUrl: getThumbUrl, registerThumb } = useBatchedThumbs({
    machine,
    entries: visibleEntries,
    link,
    capsStore,
    enabled: Boolean(caps?.known && caps?.hasThumb && reachable),
    allowAudio: Boolean(caps?.hasAudioThumb),
    thumbCache,
    containerRef: browserRootRef,
    scrollKey: wide ? 'w' : 'n',
  });

  if (unknown) return html`<${Empty}>There is no machine called ${machine}.<//>`;
  if (!reachable) {
    return html`
      <${MachineAway}
        machine=${machineObj}
        allowedSet=${allowedSet}
        wakePending=${isWaking}
        technical=${technical}
        onEnsureAwake=${onEnsureAwake}
      />
    `;
  }

  const homePath = folderChanges?.getHome?.(machine) || null;
  const crumbs = splitFileCrumbs(machine, resolvedPath, { technical, homePath });

  function handleEntryTap(e, entry) {
    e.preventDefault();
    if (entryLongPress.consumeFired()) {
      return;
    }
    if (onStartSelectWith && (selecting || e.ctrlKey || e.metaKey || e.shiftKey)) {
      selectEntry(entry.path, e.shiftKey, e.ctrlKey || e.metaKey);
      return;
    }
    if (entry.kind === 'dir') {
      onNavigateFolder(machine, entry.path);
    } else {
      onOpenFile(machine, entry, entries, partial);
    }
  }

  function renderListRow(entry, idx, list) {
    const picked = selecting && selectedPaths.has(entry.path);
    const starred = caps?.hasFav && favPathSet.has(entry.path);
    const thumbUrl = getThumbUrl(entry);
    const beforeName = idx > 0 ? list[idx - 1].name : null;
    const afterName = idx + 1 < list.length ? list[idx + 1].name : null;
    const href =
      entry.kind === 'dir'
        ? routeHref({ section: 'files', view: 'folder', machine, path: entry.path })
        : routeHref({
            section: 'files',
            view: 'folder',
            machine,
            path: resolvedPath,
            viewer: { machine, path: entry.path },
          });

    const detail = entryDetail(entry, { technical, byDate: sortPref.sort === 'modified' });
    const rowCls = ['row', 'file-row', picked ? 'picked' : '', justAddedPaths.has(entry.path) ? 'just-added' : '']
      .filter(Boolean)
      .join(' ');
    const rowEl = html`
      <a
        class=${rowCls}
        data-entry-path=${entry.path}
        data-kind=${entryCategory(entry)}
        href=${href}
        aria-label=${entry.name}
        aria-description=${[entryDetail(entry, { byDate: true }), starred ? 'favourite' : ''].filter(Boolean).join(', ') || undefined}
        title=${entry.name}
        draggable=${false}
        role=${selecting ? 'checkbox' : undefined}
        aria-checked=${selecting ? String(picked) : undefined}
        onPointerDown=${(e) => entryLongPress.start(e, entry)}
        onPointerMove=${entryLongPress.move}
        onPointerUp=${entryLongPress.cancel}
        onPointerCancel=${entryLongPress.cancel}
        onContextMenu=${(e) => entryLongPress.contextMenu(e, entry)}
        onClick=${(e) => handleEntryTap(e, entry)}
      >
        <${EntryThumb} entry=${entry} thumbUrl=${thumbUrl} registerThumb=${registerThumb} starred=${starred} />
        <span class="body">
          <${FileName}
            className=${technical ? 'title mono fn-title' : 'title fn-title'}
            name=${entry.name}
            before=${beforeName}
            after=${afterName}
            lines=${2}
            titleOnHover=${false}
          />
          ${detail ? html`<span class="sub sub-narrow">${detail}</span>` : null}
          ${technical ? html`<span class="sub sub-wide">${entryTechDetail(entry)}</span>` : null}
        </span>
        <span class="col col-size">${entry.kind !== 'dir' && entry.size != null ? formatBytes(entry.size) : ''}</span>
        <span class="col col-modified">${entry.mtime ? formatRelativeTime(entry.mtime) : ''}</span>
        ${selecting ? html`<span class="check" aria-hidden="true"></span>` : null}
      </a>
      ${!selecting && onOpenItemSheet
        ? html`<${RowMore}
            name=${entry.name}
            onOpen=${() => onOpenItemSheet(machine, entry, { canSelect: Boolean(onStartSelectWith) })}
          />`
        : null}
    `;

    if (selecting) {
      return html`<div class="entry-line" key=${entry.path}>${rowEl}</div>`;
    }

    const swipeActions = [];
    if (caps?.hasFavWrite && onToggleStar) {
      swipeActions.push({
        label: starred ? 'Unstar' : 'Star',
        tone: 'neutral',
        onAction: () => onToggleStar(machine, entry),
      });
    }
    if ((caps?.hasTransfer || caps?.hasDownload) && onSendTo) {
      swipeActions.push({
        label: 'Send to',
        tone: 'accent',
        onAction: () => onSendTo(machine, [entry]),
      });
    }

    if (swipeActions.length === 0) {
      return html`<div class="entry-line" key=${entry.path}>${rowEl}</div>`;
    }

    return html`
      <${SwipeRow} key=${entry.path} actions=${swipeActions}>
        ${rowEl}
      <//>
    `;
  }

  const listResetKey = `${machine}\0${resolvedPath}\0${sortPref.sort}\0${sortPref.order}\0${kindFilter || ''}\0${showHidden ? '1' : '0'}`;

  function renderGridCell(entry, idx, list) {
    const picked = selecting && selectedPaths.has(entry.path);
    const starred = caps?.hasFav && favPathSet.has(entry.path);
    const thumbUrl = getThumbUrl(entry);
    const isDir = entry.kind === 'dir';
    const beforeName = idx > 0 ? list[idx - 1].name : null;
    const afterName = idx + 1 < list.length ? list[idx + 1].name : null;
    const href = isDir
      ? routeHref({ section: 'files', view: 'folder', machine, path: entry.path })
      : routeHref({
          section: 'files',
          view: 'folder',
          machine,
          path: resolvedPath,
          viewer: { machine, path: entry.path },
        });
    const cls = [
      'cell',
      isDir ? 'folder' : '',
      picked ? 'picked' : '',
      justAddedPaths.has(entry.path) ? 'just-added' : '',
    ]
      .filter(Boolean)
      .join(' ');
    return html`
      <${FolderGridCell}
        key=${entry.path}
        entry=${entry}
        beforeName=${beforeName}
        afterName=${afterName}
        href=${href}
        cls=${cls}
        thumbUrl=${thumbUrl}
        selecting=${selecting}
        picked=${picked}
        starred=${starred}
        registerThumb=${registerThumb}
        onPointerDown=${(e) => entryLongPress.start(e, entry)}
        onPointerMove=${entryLongPress.move}
        onPointerUp=${entryLongPress.cancel}
        onPointerCancel=${entryLongPress.cancel}
        onContextMenu=${(e) => entryLongPress.contextMenu(e, entry)}
        onClick=${(e) => handleEntryTap(e, entry)}
      />
    `;
  }

  function renderGrid() {
    const gridItems = grid.slice(0, renderLimit);
    const otherItems = rows.slice(0, Math.max(0, renderLimit - gridItems.length));

    return html`
      <div>
        ${gridItems.length > 0
          ? html`
              <${VirtualFileGrid}
                items=${gridItems}
                renderCell=${renderGridCell}
                resetKey=${listResetKey}
                onNearEnd=${otherItems.length === 0 ? handleNearEnd : null}
                returnTarget=${activeReturnTarget}
                onReturnHandled=${onReturnHandled}
                lines=${3}
                link=${link}
                refreshSeq=${quietRefreshSeq}
              />
            `
          : null}

        ${otherItems.length > 0
          ? html`
              <p class="label">Other files</p>
              <${VirtualFileList}
                items=${otherItems}
                renderRow=${renderListRow}
                resetKey=${`${listResetKey}\0other`}
                onNearEnd=${handleNearEnd}
                returnTarget=${activeReturnTarget}
                onReturnHandled=${onReturnHandled}
                lines=${2}
                link=${link}
                refreshSeq=${quietRefreshSeq}
              />
            `
          : null}
      </div>
    `;
  }

  const atMachineFilesRoot =
    !path || path === '~' || (homePath && resolvedPath === homePath) || isMachineFilesRoot(resolvedPath);

  return html`
    <div ref=${browserRootRef} data-no-swipe="true">
      ${!hideWideChrome && !(inMachine && error && entries.length === 0)
        ? html`
            <${FolderPath} machine=${machine} path=${resolvedPath} crumbs=${crumbs}
              onNavigate=${onNavigateFolder} onSelect=${entries.length > 0 && onStartSelectWith} selecting=${selecting} inMachine=${inMachine} />
          `
        : null}

      ${atMachineFilesRoot && missingFeatures?.length > 0
        ? html`
            <${OlderMachineNote}
              machine=${machine}
              version=${capsEntry?.version || machineObj?.version || null}
              build=${capsEntry?.build || machineObj?.build || null}
              missing=${missingFeatures}
              technical=${technical}
            />
          `
        : null}

      ${kindFilter
        ? html`
            <div class="folder-filter-bar" role="status">
              <span>Showing ${KIND_FILTER_LABELS[kindFilter] || kindFilter}</span>
              ${onClearKindFilter
                ? html`
                    <button type="button" class="btn small quiet" onClick=${onClearKindFilter}>
                      Show all
                    </button>
                  `
                : null}
            </div>
          `
        : null}

      ${error?.code === 'denied' && !isPairingError(error)
        ? html`
            <${Empty}
              icon="files"
              title="You're not allowed to open this folder."
              action=${onGoHome && { label: 'Back to Files', onClick: onGoHome }}
            />
          `
        : isFileNotFoundError(error)
          ? (() => {
              const targetPath = path || '~';
              const folderName = baseFileName(targetPath) || formatPathForDisplay(targetPath, { technical });
              const directParent = parentFilePath(targetPath);
              const goTarget = nearestParent || directParent || '~';
              const goLabel = `Go to ${formatPathForDisplay(goTarget, { technical })}`;
              const findHref = buildFindItHref(machine, targetPath, { searchRoot: goTarget });
              const gone = directParent
                ? `${folderName} is not in ${formatPathForDisplay(directParent, { technical })} on ${machine} any more`
                : `${formatPathForDisplay(targetPath, { technical })} is not on ${machine} any more`;
              return html`
                <${Empty}
                  icon="search"
                  title=${gone}
                  action=${[
                    { label: goLabel, primary: true, onClick: () => onNavigateFolder(machine, goTarget) },
                    {
                      label: 'Find it',
                      href: findHref,
                      onClick(e) {
                        if (!onOpenSearch) return;
                        e.preventDefault();
                        onOpenSearch(baseFileName(targetPath) || '', machine, goTarget);
                      },
                    },
                  ]}
                >
                  It may have been moved, renamed or deleted.
                <//>
              `;
            })()
          : isFile
            ? html`
                <${Empty}
                  icon="files"
                  title=${`${baseFileName(path)} is not a folder`}
                  action=${{
                    label: `Go to ${formatPathForDisplay(parentFilePath(path) || '~', { technical })}`,
                    primary: true,
                    onClick: () => onNavigateFolder(machine, parentFilePath(path) || '~'),
                  }}
                />
              `
          : error
            ? html`
                <${UnreadNotice}
                  error=${error}
                  alone=${true}
                  technical=${technical}
                  deviceNoun=${deviceNoun}
                  onRetry=${() => runDirectoryFetch()}
                  onAsk=${() => runDirectoryFetch({ quiet: true })}
                />
              `
            : null}

      ${error?.code === 'denied' || isFileNotFoundError(error) || isFile
        ? null
        : loading
          ? html`<${Loading} label="Loading folder" from=${machine} />`
          : entries.length === 0 && !error
            ? kindFilter
              ? html`
                  <${Empty}>
                    No ${(KIND_FILTER_LABELS[kindFilter] || kindFilter).toLowerCase()} ${partial ? 'among the first items' : ''} in this folder.
                  <//>
                `
              : html`
                  <${Empty}
                    icon="files"
                    action=${[
                      caps?.hasUpload && onUpload && {
                        label: `Add from this ${deviceNoun}`,
                        onClick: () => onUpload(machine, resolvedPath),
                      },
                      caps?.hasMkdir && onNewFolder && {
                        label: 'New folder',
                        onClick: () => onNewFolder(machine, resolvedPath),
                      },
                    ]}
                  >
                    ${showHidden ? 'This folder is empty.' : 'Nothing here. Hidden files are not shown.'}
                  <//>
                `
            : effectiveMode === 'grid'
              ? renderGrid()
              : html`
                  <${VirtualFileList}
                    items=${visibleEntries}
                    renderRow=${renderListRow}
                    resetKey=${listResetKey}
                    onNearEnd=${handleNearEnd}
                    returnTarget=${activeReturnTarget}
                    onReturnHandled=${onReturnHandled}
                    lines=${2}
                    link=${link}
                    refreshSeq=${quietRefreshSeq}
                  />
                `}

      ${!error && oldTruncated
        ? html`
            <p class="folder-limit-note">
              ${kindFilter ? 'Only looked at' : 'Showing'} the first ${rawEntries.length.toLocaleString()}. Update Legion on ${machine} to see everything.
            </p>
          `
        : null}

      ${!error && !loading && (hasMoreToRender || hasMorePages)
        ? html`
            <div ref=${pagerRef} class="folder-pager">
              <span>${formatShowingCount(visibleEntries.length, total, totalExact)}</span>
              ${pageError && !hasMoreToRender
                ? html`<span class="field-err" role="status">${plainErrorMessage(pageError, undefined, { technical, deviceNoun })}</span>`
                : null}
              <button
                type="button"
                class="btn small"
                disabled=${loadingMore}
                onClick=${() => {
                  if (hasMoreToRender) setRenderLimit((n) => n + RENDER_STEP);
                  else loadNextPage({ manual: true });
                }}
              >
                ${loadingMore ? 'Loading more…' : pageError && !hasMoreToRender ? 'Try again' : 'Show more'}
              </button>
            </div>
          `
        : null}
      ${refreshFailures > 1 && html`
        <div class="folder-retry" role="status">
          <span>Not refreshed. This list may be old.</span>
          <button type="button" class="btn small" onClick=${() => coalescedRef.current?.trigger({ highlightNew: false })}>
            Try again
          </button>
        </div>
      `}
    </div>
  `;
}

// ── Search View ──────────────────────────────────────────────────────────────────────────────

export function FilesSearchView({
  route,
  machines,
  favourites,
  caps,
  capsStore = null,
  link,
  technical,
  showHidden = false,
  thumbCache,
  wide = false,
  onRegisterRefresh = null,
  onRefreshFleet = null,
  pathChangedRef,
  onNavigateFolder,
  onOpenFile,
  onOpenItemSheet = null,
  onResultCountChange,
  onClearFilters,
  allowedSet,
  wakePendingSet = null,
  onEnsureAwake,
}) {
  const scopeMachine = route.machine || null;
  const scopePath = route.path || null;
  const q = route.query?.q || '';
  const kinds = route.query?.kinds || [];
  const size = route.query?.size || '';
  const changed = route.query?.changed || '';
  const kindsKey = kinds.join(',');
  const searchLongPress = useItemLongPress(
    useCallback(
      (hit) => {
        if (!onOpenItemSheet || !hit) return;
        onOpenItemSheet(hit.machine, hit.entry);
      },
      [onOpenItemSheet],
    ),
  );

  // What each machine answered: `entries`, whether that is all (`searching`, `truncated`,
  // `outOfTime`), and the `error` it failed with.
  const [hits, setHits] = useState({});
  const [searchRev, setSearchRev] = useState(0);
  const lastSearchRef = useRef('');
  /** Runs the open search on the machines named. */
  const searchRef = useRef(null);
  /** The machines that were asked what is searched for now. */
  const searchedRef = useRef(new Set());
  const refreshResolversRef = useRef([]);

  const checkOffRef = useRef(null);
  // One that has come on since is found out now, and searched then.
  checkOffRef.current = () => {
    if (machines.some((m) => !m.reachable)) onRefreshFleet?.({ background: true, forceOffline: true });
  };
  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(
      () =>
        new Promise((resolve) => {
          refreshResolversRef.current.push(resolve);
          setSearchRev((n) => n + 1);
          checkOffRef.current();
        }),
    );
  }, [onRegisterRefresh]);

  // Batch-load thumbnails for picture, video, and audio search hits (up to 32 per machine call)
  // with retry backoff.
  const allowSearchAudio = Boolean(capsStore || caps?.hasAudioThumb);
  const searchThumbsByMachine = useMemo(() => {
    const map = new Map();
    for (const [mName, hit] of Object.entries(hits)) {
      const eligible = [];
      for (const entry of hit.entries || []) {
        if (!isThumbEligible(entry, { allowAudio: allowSearchAudio })) continue;
        eligible.push({
          path: entry.path,
          mtime: entry.mtime || '',
          isAudio: entryCategory(entry) === 'audio',
        });
      }
      if (eligible.length > 0) map.set(mName, eligible);
    }
    return map;
  }, [hits, allowSearchAudio]);

  useMultiMachineThumbs({
    itemsByMachine: searchThumbsByMachine,
    enabled: Boolean(capsStore || caps?.hasThumb),
    link,
    capsStore,
    thumbCache,
  });

  const favKeySet = useMemo(
    () => new Set((favourites || []).map((f) => `${f.machine}\0${f.path}`)),
    [favourites],
  );

  // One that has not said yet whether it is on is asked too, or it would be left out without a word.
  const isAsked = (m) => m.reachable || m.asking;
  const refused = machines.filter((m) => !isAsked(m) && machineRefused(m)).map((m) => m.name);
  const off = machines.filter((m) => !isAsked(m) && !machineRefused(m)).map((m) => m.name);
  const requests = findRequests(kinds, Boolean(size));
  const scope = machines.find((m) => m.name === scopeMachine);
  const scopeAway = Boolean(scope) && !isAsked(scope);
  const machineOrder =
    requests.length === 0 || scopeAway ? [] : scopeMachine ? [scopeMachine] : machines.filter(isAsked).map((m) => m.name);
  const searchedKey = machineOrder.join(',');
  const hasCriteria = Boolean(q.trim() || kinds.length > 0 || size || changed);

  useEffect(() => {
    // The same search again keeps what it found until the new answers arrive. Another one starts empty.
    const search = JSON.stringify([q.trim(), kindsKey, size, changed, showHidden, scopeMachine, scopePath]);
    const again = search === lastSearchRef.current;
    lastSearchRef.current = search;
    setHits((prev) =>
      again
        ? Object.fromEntries(
            Object.entries(prev).filter(([, hit]) => hit.entries).map(([name, hit]) => [name, { ...hit, error: null }]),
          )
        : {},
    );
    // A refresh waits for the search on the screen, and not for one that was replaced.
    const settle = () => refreshResolversRef.current.splice(0).forEach((resolve) => resolve());
    if (!hasCriteria) {
      settle();
      return undefined;
    }
    const ctrl = new AbortController();

    const { min_size, max_size } = sizePresetBounds(size);
    const modified_after = changedPresetCutoff(changed);

    const basePath = (scopeMachine && scopePath) || '~';
    const buildArgs = (mCaps) => {
      if (!mCaps?.hasFindEnhanced) {
        // Older node degrade: basic glob/kind + client-side filtering.
        const args = { path: basePath, limit: 300 };
        const glob = buildOldFindGlob(q);
        if (glob) args.glob = glob;
        if (kindsKey === 'folder') args.kind = 'dir';
        // It has one switch for hidden files and for what Git ignores.
        if (showHidden) args.ignore = false;
        return [args];
      }
      const args = { path: basePath, limit: 100, hidden: showHidden };
      if (q.trim()) args.name = q.trim();
      if (mCaps.hasFindFilters) {
        if (min_size != null) args.min_size = min_size;
        if (max_size != null) args.max_size = max_size;
        if (modified_after) args.modified_after = modified_after;
      }
      return requests.map((request) => ({ ...args, ...request }));
    };

    const searchMachine = async (mName, showFirst) => {
      if (capsStore) await capsStore.ensure(mName, { signal: ctrl.signal });
      const mCaps = capsStore ? capsStore.fileCapabilities(mName) : caps;
      const find = async (more = {}) => {
        const answers = await Promise.all(
          buildArgs(mCaps).map(async (own) => {
            const args = { ...own, ...more };
            if (!capsStore) return link.call('fs.find', args, { on: mName, signal: ctrl.signal });
            // Each machine gets only what its own version understands.
            const optional = Object.keys(args).filter((key) => key !== 'path');
            return (await capsStore.call('fs.find', args, { on: mName, optional, signal: ctrl.signal })).value;
          }),
        );
        return {
          entries: filterEntries(
            normalizeFindEntries(answers.flatMap((res) => res?.matches || res?.entries || [])),
            {
              hidden: showHidden,
              query: q.trim(),
              categories: kinds,
              minSize: min_size,
              maxSize: max_size,
              modifiedAfter: modified_after,
            },
          ),
          truncated: answers.some((res) => res?.truncated),
          outOfTime: answers.some((res) => res?.reason === 'time'),
        };
      };
      const first = await find();
      if (first.truncated || !mCaps?.hasFindEnhanced) return first;
      // So far it passed over what Git ignores and other drives. That comes last, so that it does
      // not crowd out the rest.
      if (first.entries.length > 0) showFirst({ ...first, searching: true });
      let rest;
      try {
        rest = await find({ ignore: false, cross_filesystems: true });
      } catch (error) {
        if (first.entries.length === 0) throw error;
        return { ...first, truncated: true, outOfTime: true };
      }
      const seen = new Set(first.entries.map((entry) => entry.path));
      return { ...rest, entries: [...first.entries, ...rest.entries.filter((entry) => !seen.has(entry.path))] };
    };

    searchRef.current = (names) => {
      for (const name of names) searchedRef.current.add(name);
      return Promise.all(
        names.map(async (mName) => {
          const show = (hit) => {
            if (ctrl.signal.aborted || !searchedRef.current.has(mName)) return;
            setHits((prev) => {
              const next = { ...prev[mName], searching: false, error: null, ...hit };
              // Half an answer does not take away what was found before.
              if (hit.searching && prev[mName]?.entries?.length > 0) next.entries = prev[mName].entries;
              return { ...prev, [mName]: next };
            });
          };
          try {
            show(await searchMachine(mName, show));
          } catch (error) {
            show({ error });
          }
        }),
      );
    };
    searchedRef.current.clear();
    searchRef.current(machineOrder).then(() => {
      if (!ctrl.signal.aborted) settle();
    });

    return () => ctrl.abort();
  }, [q, kindsKey, size, changed, showHidden, scopeMachine, scopePath, capsStore, link, searchRev]);

  // One that comes on, or back, is searched too, and what one found that went off goes with it. What
  // the others are doing goes on.
  useEffect(() => {
    const gone = [...searchedRef.current].filter((name) => !machineOrder.includes(name));
    for (const name of gone) searchedRef.current.delete(name);
    if (gone.length > 0) setHits((prev) => Object.fromEntries(Object.entries(prev).filter(([name]) => !gone.includes(name))));
    const fresh = machineOrder.filter((name) => !searchedRef.current.has(name));
    if (hasCriteria && fresh.length > 0) searchRef.current(fresh);
  }, [searchedKey, hasCriteria]);

  useEffect(() => () => refreshResolversRef.current.splice(0).forEach((resolve) => resolve()), []);

  // What was just deleted, renamed or moved here (`to` is its new path) changes at once, and the
  // search is asked again, because an answer on its way may still have it.
  useEffect(() => {
    pathChangedRef.current = (machine, from, to, isDir) => {
      const follow = (entry) => {
        if (!pathMatchesTarget(entry.path, from, isDir)) return [entry];
        const path = to && rewriteMatchedPath(entry.path, from, to, isDir);
        return path ? [{ ...entry, path, name: baseFileName(path) }] : [];
      };
      setHits((prev) =>
        prev[machine]?.entries
          ? { ...prev, [machine]: { ...prev[machine], entries: prev[machine].entries.flatMap(follow) } }
          : prev,
      );
      setSearchRev((n) => n + 1);
    };
    return () => {
      pathChangedRef.current = null;
    };
  }, []);

  const failed = machineOrder.filter((mName) => hits[mName]?.error);
  const again = failed.filter((mName) => canAskAgain(hits[mName].error));
  const answered = machineOrder.filter((mName) => hits[mName]?.entries && !hits[mName].error);
  const withMatches = machineOrder.filter((mName) => hits[mName]?.entries?.length > 0);
  const totalMatches = withMatches.reduce((sum, mName) => sum + hits[mName].entries.length, 0);
  const isSearching = machineOrder.some((mName) => !hits[mName] || hits[mName].searching);
  const more = isSearching || withMatches.some((mName) => hits[mName].truncated);
  useEffect(() => {
    onResultCountChange?.({ count: totalMatches, machineCount: withMatches.length, more });
  }, [totalMatches, withMatches.length, more]);
  // Once the person has stopped typing, not with every letter.
  const [said, setSaid] = useState('');
  useEffect(() => {
    setSaid('');
    if (isSearching || totalMatches === 0) return undefined;
    const timer = window.setTimeout(() => setSaid(`${totalMatches}${more ? ' or more' : ''} found`), 1000);
    return () => window.clearTimeout(timer);
  }, [isSearching, totalMatches, more]);

  if (scopeMachine && !scope && machines.length > 0 && scopeMachine !== PENDING_LOCAL_MACHINE_NAME) {
    return html`<${Empty}>There is no machine called ${scopeMachine}.<//>`;
  }
  if (scopeAway) {
    return html`
      <${MachineAway}
        machine=${scope}
        allowedSet=${allowedSet}
        wakePending=${wakePendingSet?.has(scopeMachine)}
        technical=${technical}
        onEnsureAwake=${onEnsureAwake}
      />
    `;
  }
  if (!hasCriteria) {
    return html`<${Empty} icon="search">Type a name or pick a kind.<//>`;
  }

  // No machines at all means that the list of them is still on its way.
  const nothingYet = machineOrder.length > 0 ? !machineOrder.some((mName) => hits[mName]) : requests.length > 0 && machines.length === 0;
  // These may have more, and without a match they have not shown that there is none.
  const unfinished = answered.filter(
    (mName) => hits[mName].outOfTime || (hits[mName].truncated && hits[mName].entries.length === 0),
  );
  const nothingFound = answered.length > 0 && totalMatches === 0 && unfinished.length === 0 && !isSearching;
  const hasActiveFilters = kinds.length > 0 || Boolean(size) || Boolean(changed);
  // A wide window names the one machine that is searched above its results.
  const named = wide && Boolean(scopeMachine);

  return html`
    <div>
      <p class="sr-only" role="status">${said}</p>
      ${failed.length > 0
        ? html`<${UnreadNotice}
            error=${hits[again[0] || failed[0]].error}
            title=${`Could not search ${joinNames(failed)}.`}
            hint=${failed.length === 1 ? plainErrorMessage(hits[failed[0]].error, '', { technical }) : null}
            technical=${technical}
            onRetry=${() => setSearchRev((n) => n + 1)}
            onAsk=${() => searchRef.current(again)}
            alone=${totalMatches === 0 && !nothingYet}
          />`
        : null}
      ${nothingYet
        ? html`<${Loading} label="Searching" from=${joinNames(machineOrder.filter((mName) => !hits[mName]))} />`
        : nothingFound
          ? html`
              <${Empty}
                icon="search"
                action=${[
                  hasActiveFilters && onClearFilters && { label: 'Clear filters', onClick: onClearFilters },
                  {
                    label: 'Search inside files',
                    href: routeHref({ section: 'actions', action: 'text-search', item: machineOrder.length === 1 ? machineOrder[0] : null }),
                  },
                ]}
              >
                ${failed.length > 0 ? `Nothing found on ${joinNames(answered)}.` : 'Nothing found.'}${showHidden ? '' : ' Hidden files were not searched.'}
              <//>
            `
          : machineOrder.map((mName) => {
              const items = hits[mName]?.entries;
              if (!hits[mName]) {
                return html`
                  <div key=${mName} class="search-group">
                    ${named ? null : html`<p class="label"><${FileNameSingle} name=${mName} lines=${2} /></p>`}
                    <p class="search-note late">Searching…</p>
                  </div>
                `;
              }
              if (!items?.length) return null;
              return html`
                <div key=${mName} class="search-group">
                  ${named ? null : html`<p class="label"><${FileNameSingle} name=${mName} lines=${2} /></p>`}
                  <${FileNameList} className="list" lines=${2} dim=${false}>
                    ${items.map((entry, idx) => {
                      const parent = parentFilePath(entry.path) || '~';
                      const where = formatPathForDisplay(parent, { technical });
                      const size = entry.kind !== 'dir' && entry.size != null ? formatBytes(entry.size) : '';
                      const machineHasFav = capsStore ? capsStore.hasTool(mName, 'fav.list') : caps?.hasFav;
                      const starred = machineHasFav && favKeySet.has(`${mName}\0${entry.path}`);
                      const thumbHit = thumbCache.get(thumbCacheKey(mName, entry.path, entry.mtime || '', 128));
                      const thumbUrl = thumbHit && !thumbHit.failed ? thumbHit.url : null;
                      const prevName = idx > 0 ? items[idx - 1].name : null;
                      const nextName = idx + 1 < items.length ? items[idx + 1].name : null;
                      const hitPayload = { machine: mName, entry };
                      return html`
                        <div class="entry-line" key=${entry.path}>
                        <a
                          class="row file-row"
                          aria-label=${entry.name}
                          aria-description=${[where, size].filter(Boolean).join(', ')}
                          title=${entry.name}
                          href=${entry.kind === 'dir'
                            ? routeHref({ section: 'files', view: 'folder', machine: mName, path: entry.path })
                            : routeHref({ ...route, viewer: { machine: mName, path: entry.path } })}
                          onPointerDown=${(e) => searchLongPress.start(e, hitPayload)}
                          onPointerMove=${searchLongPress.move}
                          onPointerUp=${searchLongPress.cancel}
                          onPointerCancel=${searchLongPress.cancel}
                          onContextMenu=${(e) => searchLongPress.contextMenu(e, hitPayload)}
                          onClick=${(e) => {
                            e.preventDefault();
                            if (searchLongPress.consumeFired()) return;
                            if (entry.kind === 'dir') onNavigateFolder(mName, entry.path);
                            else onOpenFile(mName, entry, items, hits[mName].truncated || hits[mName].searching);
                          }}
                        >
                          <${EntryThumb} entry=${entry} thumbUrl=${thumbUrl} starred=${starred} />
                          <span class="body">
                            <${FileName}
                              className=${technical ? 'title mono fn-title' : 'title fn-title'}
                              name=${entry.name}
                              before=${prevName}
                              after=${nextName}
                              lines=${2}
                              dim=${false}
                              highlight=${q}
                              titleOnHover=${false}
                            />
                            <span class="sub sub-narrow">${[where, size].filter(Boolean).join(', ')}</span>
                            <span class="sub sub-wide">${where}</span>
                          </span>
                          <span class="col col-size">${size}</span>
                          <span class="col col-modified">${entry.mtime ? formatRelativeTime(entry.mtime) : ''}</span>
                        </a>
                        ${onOpenItemSheet
                          ? html`<${RowMore} name=${entry.name} onOpen=${() => onOpenItemSheet(mName, entry)} />`
                          : null}
                        </div>
                      `;
                    })}
                  <//>
                  ${hits[mName].searching
                    ? html`<p class="search-note late">Searching…</p>`
                    : hits[mName].truncated && !hits[mName].outOfTime
                      ? html`<p class="search-note">Showing the first ${items.length} matches on ${mName}. Narrow your search to see more.</p>`
                      : null}
                </div>
              `;
            })}

      ${unfinished.length > 0
        ? html`
            <p class="search-note">
              ${totalMatches === 0 && !isSearching ? 'Nothing found, but not' : 'Not'} all of ${joinNames(unfinished)} was searched. Try a smaller folder.
            </p>
          `
        : null}
      ${kinds.includes('folder') && size
        ? html`<p class="search-note">Folders are left out, because their size is not known.</p>`
        : null}
      ${!scopeMachine && requests.length > 0
        ? html`
            ${off.length > 0
              ? html`<p class="search-note">${joinNames(off)} ${off.length === 1 ? 'is off and was' : 'are off and were'} not searched.</p>`
              : null}
            ${refused.length > 0
              ? html`<p class="search-note">${joinNames(refused)} refused this device and ${refused.length === 1 ? 'was' : 'were'} not searched.</p>`
              : null}
          `
        : null}
    </div>
  `;
}

// ── Favourites & Recent Views ────────────────────────────────────────────────────────────────

function FavouritesView({
  favourites,
  loaded,
  error = null,
  onRetry,
  machines,
  technical,
  onNavigateFolder,
  onOpenFile,
  onOpenItemSheet = null,
  onOpenMissing = null,
  onTogglePin,
  onRemoveFav,
  caps,
}) {
  const reachableMap = useMemo(() => new Map((machines || []).map((m) => [m.name, Boolean(m.reachable)])), [machines]);
  const favMenu = useCallback(
    (item) => {
      if (!onOpenItemSheet || !item) return;
      onOpenItemSheet(item.machine, {
        name: item.label || baseFileName(item.path),
        path: item.path,
        kind: item.kind || 'file',
        category: item.category,
      });
    },
    [onOpenItemSheet],
  );
  const favLongPress = useItemLongPress(favMenu);
  const notice = error ? html`<${UnreadListNotice} what="favourites" error=${error} onRetry=${onRetry} alone=${favourites.length === 0} />` : null;
  if (favourites.length === 0) {
    if (notice) return notice;
    if (!loaded) return html`<${Loading} label="Loading favourites" />`;
    return html`<${Empty} icon="star">Star a file or folder to find it here from any device.<//>`;
  }
  return html`
    ${notice}
    <${FileNameList} className="list" lines=${2}>
      ${favourites.map((item, idx) => {
        const label = item.label || baseFileName(item.path);
        const prevLabel = idx > 0 ? favourites[idx - 1].label || baseFileName(favourites[idx - 1].path) : null;
        const nextLabel =
          idx + 1 < favourites.length ? favourites[idx + 1].label || baseFileName(favourites[idx + 1].path) : null;
        const missing = isFavouriteMissing(item, reachableMap);
        const sub = missing
          ? missingReasonSubtitle(item)
          : `${shortName(item.machine)}, ${formatPathForDisplay(parentFilePath(item.path) || item.path, { technical })}`;
        const href =
          item.kind === 'dir'
            ? routeHref({ section: 'files', view: 'folder', machine: item.machine, path: item.path })
            : routeHref({ section: 'files', view: 'favourites', viewer: { machine: item.machine, path: item.path } });
        const rowEl = html`
          <a
            class=${missing ? 'row file-row missing' : 'row file-row'}
            href=${href}
            aria-label=${label}
            aria-description=${sub}
            title=${label}
            onPointerDown=${(e) => favLongPress.start(e, item)}
            onPointerMove=${favLongPress.move}
            onPointerUp=${favLongPress.cancel}
            onPointerCancel=${favLongPress.cancel}
            onContextMenu=${(e) => favLongPress.contextMenu(e, item)}
            onClick=${(e) => {
              e.preventDefault();
              if (favLongPress.consumeFired()) return;
              if (missing && onOpenMissing) {
                onOpenMissing(item);
                return;
              }
              if (item.kind === 'dir') onNavigateFolder(item.machine, item.path);
              else
                onOpenFile(item.machine, {
                  name: label,
                  path: item.path,
                  kind: 'file',
                  category: item.category,
                });
            }}
          >
            <${EntryThumb} entry=${{ ...item, name: label }} />
            <span class="row-pair name-pair">
              <span class="body">
                <${FileName}
                  className="title fn-title"
                  name=${label}
                  before=${prevLabel}
                  after=${nextLabel}
                  lines=${2}
                  titleOnHover=${false}
                />
                <span class="sub">${sub}</span>
              </span>
              ${item.pinned && !missing ? html`<span class="row-fact">Pinned</span>` : null}
            </span>
          </a>
          <${RowMore}
            name=${label}
            onOpen=${() => (missing && onOpenMissing ? onOpenMissing(item) : favMenu(item))}
          />
        `;
        if (!caps?.hasFavWrite) return html`<div class="entry-line" key=${item.id}>${rowEl}</div>`;
        return html`
          <${SwipeRow}
            key=${item.id}
            actions=${[
              {
                label: item.pinned ? 'Unpin' : 'Pin',
                tone: 'neutral',
                onAction: () => onTogglePin && onTogglePin(item),
              },
              {
                label: 'Remove',
                tone: 'danger',
                onAction: () => onRemoveFav && onRemoveFav(item),
              },
            ]}
          >
            ${rowEl}
          <//>
        `;
      })}
    <//>
  `;
}

function RecentView({
  recentFiles,
  machines,
  missingRecents = null,
  asItIsNow,
  deviceNoun,
  technical,
  onOpenFile,
  onOpenItemSheet = null,
  onOpenMissing = null,
  onCheckRecents = null,
}) {
  const reachableMap = useMemo(() => new Map((machines || []).map((m) => [m.name, Boolean(m.reachable)])), [machines]);
  const on = (machines || []).filter((m) => m.reachable).map((m) => m.name).join('\n');
  useEffect(() => {
    if (typeof onCheckRecents === 'function') {
      onCheckRecents(recentFiles);
    }
  }, [onCheckRecents, recentFiles, on]);

  const recentMenu = useCallback(
    (item) => {
      if (!onOpenItemSheet || !item) return;
      const { size, mtime } = asItIsNow(item);
      onOpenItemSheet(item.machine, {
        name: item.name || baseFileName(item.path),
        path: item.path,
        kind: item.kind || 'file',
        category: item.category,
        size,
        mtime,
      });
    },
    [onOpenItemSheet, asItIsNow],
  );
  const recentLongPress = useItemLongPress(recentMenu);
  if (!recentFiles || recentFiles.length === 0) {
    return html`<${Empty} icon="timer">Files you open on this ${deviceNoun} appear here.<//>`;
  }
  return html`
    <${FileNameList} className="list" lines=${2}>
      ${recentFiles.map((item, idx) => {
        const label = item.name || baseFileName(item.path);
        const prevLabel = idx > 0 ? recentFiles[idx - 1].name || baseFileName(recentFiles[idx - 1].path) : null;
        const nextLabel =
          idx + 1 < recentFiles.length ? recentFiles[idx + 1].name || baseFileName(recentFiles[idx + 1].path) : null;
        const missing =
          Boolean(missingRecents?.has(`${item.machine}\0${item.path}`)) &&
          (!reachableMap.has(item.machine) || reachableMap.get(item.machine));
        const sub = missing
          ? missingReasonSubtitle({ machine: item.machine })
          : `${shortName(item.machine)}, ${formatPathForDisplay(parentFilePath(item.path) || item.path, { technical })}`;
        return html`
          <div class="entry-line" key=${`${item.machine}:${item.path}`}>
          <a
            class=${missing ? 'row file-row missing' : 'row file-row'}
            href=${routeHref({ section: 'files', view: 'recent', viewer: { machine: item.machine, path: item.path } })}
            aria-label=${label}
            aria-description=${sub}
            title=${label}
            onPointerDown=${(e) => recentLongPress.start(e, item)}
            onPointerMove=${recentLongPress.move}
            onPointerUp=${recentLongPress.cancel}
            onPointerCancel=${recentLongPress.cancel}
            onContextMenu=${(e) => recentLongPress.contextMenu(e, item)}
            onClick=${(e) => {
              e.preventDefault();
              if (recentLongPress.consumeFired()) return;
              if (missing && onOpenMissing) {
                onOpenMissing(item);
                return;
              }
              onOpenFile(item.machine, asItIsNow(item));
            }}
          >
            <${EntryThumb} entry=${{ ...item, name: label }} />
            <span class="row-pair name-pair">
              <span class="body">
                <${FileName}
                  className=${technical ? 'title mono fn-title' : 'title fn-title'}
                  name=${label}
                  before=${prevLabel}
                  after=${nextLabel}
                  lines=${2}
                  titleOnHover=${false}
                />
                <span class="sub">${sub}</span>
              </span>
              ${item.openedAt && !missing ? html`<span class="row-fact">${formatRelativeTime(item.openedAt)}</span>` : null}
            </span>
          </a>
          <${RowMore}
            name=${label}
            onOpen=${() => (missing && onOpenMissing ? onOpenMissing(item) : recentMenu(item))}
          />
          </div>
        `;
      })}
    <//>
  `;
}

// ── Sync Folder Detail View ──────────────────────────────────────────────────────────────────

function SyncFolderView({
  syncId,
  localNode,
  machines,
  link,
  technical,
  canChange,
  onRegisterRefresh = null,
  onNavigateFolder,
  onRequestConfirm,
  onOpenOverlay,
  onCloseSync,
}) {
  const [detail, setDetail] = useState(null);
  const [error, setError] = useState(null);
  // What the switch was just set to, until the machine has answered.
  const wanted = useChanges()(localNode, `sync ${syncId}`);
  const [pauseError, setPauseError] = useState(null);
  const seqRef = useRef(0);
  const shownRef = useRef(true);
  const stopped = useRef(false);

  const load = useCallback(() => {
    // It is gone, and so is this screen in a moment.
    if (stopped.current) return null;
    const seq = ++seqRef.current;
    return link.call('sync.status', { id: syncId }, { on: localNode }).then(
      (res) => {
        if (seq !== seqRef.current) return;
        setError(null);
        setDetail(res);
      },
      (err) => {
        if (seq !== seqRef.current) return;
        setError(err);
        if (err?.code === 'not_found') setDetail(null);
      },
    );
  }, [link, syncId, localNode]);
  useReadAgain((machine) => (machine === localNode ? load() : null));

  useEffect(() => {
    load();
  }, [load]);

  // While files are on their way, how many are left is asked again once the last answer is here.
  useEffect(() => {
    if (!detail?.members?.some((mem) => mem.state === 'syncing')) return undefined;
    let asked = false;
    const timer = window.setInterval(() => {
      if (asked || !isForegroundVisible(link)) return;
      asked = true;
      load();
    }, 5000);
    return () => window.clearInterval(timer);
  }, [detail, load, link]);

  useEffect(() => {
    shownRef.current = true;
    return () => {
      shownRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => load());
  }, [onRegisterRefresh, load]);

  if (error && !detail) {
    return error.code === 'not_found'
      ? html`<${Empty}>This folder is not kept in sync any more.<//>`
      : html`<${UnreadNotice} className=${isSilence(error) ? 'home-away' : ''} error=${error} onRetry=${load} alone=${true} />`;
  }
  if (!detail) return html`<${Loading} label="Loading synced folder" from=${localNode} />`;

  const onlineMap = new Map((machines || []).map((m) => [m.name, m]));

  function openSyncSheet(kind) {
    onOpenOverlay?.({
      kind,
      syncFolder: detail,
      onChanged: () => readAgain(localNode),
    });
  }

  async function togglePause(checked) {
    setPauseError(null);
    try {
      await change(
        localNode,
        `sync ${detail.id}`,
        async () => {
          await link.call(checked ? 'sync.pause' : 'sync.resume', { id: detail.id }, { on: localNode });
          setDetail((prev) => ({ ...prev, paused: checked }));
        },
        { paused: checked },
      );
    } catch (err) {
      if (shownRef.current) setPauseError(err);
      else sayLate(`${checked ? 'Pausing' : 'Resuming'} ${detail.name}`, err);
    }
  }

  function confirmStopSync() {
    if (!onRequestConfirm) return;
    onRequestConfirm({
      title: `Stop syncing ${shortName(detail.name)}?`,
      doing: `Ending the sync of ${shortName(detail.name)}`,
      summary: 'The files stay on every machine, and future changes will no longer be copied between them.',
      confirmLabel: 'Stop syncing',
      danger: true,
      canDryRun: false,
      async onConfirm() {
        await change(localNode, `sync ${detail.id}`, async () => {
          await link.call('sync.delete', { id: detail.id }, { on: localNode });
          stopped.current = true;
        });
        // The sheet runs this once it has gone. Going while it is open would only lead back here.
        return onCloseSync;
      },
    });
  }

  const conflictsCount = detail.conflicts_count ?? detail.conflicts?.length ?? 0;
  const binCount = detail.bin_count ?? detail.bin?.length ?? 0;
  // A path that is the same everywhere is not worth a column.
  const samePath = new Set((detail.members || []).map((mem) => formatPathForDisplay(mem.path))).size < 2;

  return html`
    <div class="sync-folder">
      ${error ? html`<${UnreadNotice} error=${error} onRetry=${load} />` : null}
      ${conflictsCount > 0 || binCount > 0
        ? html`
            <div class="list">
              ${conflictsCount > 0
                ? html`
                    <button type="button" class="row" onClick=${() => openSyncSheet('sync-conflicts')}>
                      <span class="dot look" aria-hidden="true"></span>
                      <span class="body">
                        <span class="title">
                          ${conflictsCount === 1 ? '1 file has two versions' : `${conflictsCount} files have two versions`}
                        </span>
                        <span class="sub wrap">Choose which to keep.</span>
                      </span>
                      <span class="chev" aria-hidden="true">›</span>
                    </button>
                  `
                : null}
              ${binCount > 0
                ? html`
                    <button type="button" class="row" onClick=${() => openSyncSheet('sync-bin')}>
                      <span class="place-icon" aria-hidden="true"><${Icon} name="bin" /></span>
                      <span class="body">
                        <span class="title">
                          ${binCount === 1 ? '1 deleted file' : `${binCount} deleted files`}
                        </span>
                        <span class="sub">Kept for 30 days</span>
                      </span>
                      <span class="chev" aria-hidden="true">›</span>
                    </button>
                  `
                : null}
            </div>
          `
        : null}

      <p class="label label-row">
        <span>Open on</span>
        ${detail.file_count
          ? html`<span class="label-fact">
              ${`${detail.file_count === 1 ? '1 file' : `${detail.file_count.toLocaleString()} files`}, ${formatBytes(detail.total_bytes || 0)}`}
            </span>`
          : null}
      </p>
      <div class="list">
        ${(detail.members || []).map((mem) => {
          const m = onlineMap.get(mem.machine);
          const isOff = m ? !isOn(m) : mem.state === 'waiting';
          const isBusy = !isOff && mem.state === 'syncing';
          const sentence =
            mem.sentence || (isOff ? 'Off' : isBusy ? 'Syncing…' : detail.paused ? 'Paused' : 'Up to date');
          return html`
            <a
              key=${mem.machine}
              class=${isOff ? 'row off' : 'row'}
              href=${routeHref({ section: 'files', view: 'folder', machine: mem.machine, path: mem.path })}
              onClick=${(e) => {
                e.preventDefault();
                onNavigateFolder(mem.machine, mem.path);
              }}
            >
              <span class=${isOff ? 'dot off' : isBusy ? 'dot busy' : 'dot'} aria-hidden="true"></span>
              <span class="body">
                <span class="title">${mem.machine}</span>
                <span class="sub wrap">${withCommas(sentence)}</span>
                ${isBusy && typeof mem.progress_pct === 'number'
                  ? html`<${ProgressBar} value=${mem.progress_pct} />`
                  : null}
              </span>
              ${technical || !samePath
                ? html`<span class="row-fact row-path" title=${mem.path}>${formatPathForDisplay(mem.path, { technical })}</span>`
                : null}
              <span class="chev" aria-hidden="true">›</span>
            </a>
          `;
        })}
      </div>

      ${canChange
        ? html`
            <div class="list files-shortcuts">
              <label class="row switch row-switch">
                <span class="body"><span class="title">Pause syncing</span></span>
                <input
                  type="checkbox"
                  disabled=${wanted !== null}
                  checked=${wanted?.paused ?? Boolean(detail.paused)}
                  onChange=${(e) => togglePause(e.target.checked)}
                />
              </label>
              ${pauseError ? html`<${Notice} error=${pauseError} />` : null}
            </div>

            <div class="actions">
              <button type="button" class="btn" onClick=${() => openSyncSheet('sync-add')}>Add a machine</button>
              <button type="button" class="btn" disabled=${wanted !== null} onClick=${confirmStopSync}>Stop syncing</button>
            </div>
          `
        : null}
    </div>
  `;
}

// ── Top-level FilesView orchestrating screens, viewer, and sheets ────────────────────────────

/** `inMachine`: shown in the Files tab of a machine, where the route is that machine's home. */
export function FilesView({
  inMachine = false,
  shownName = null,
  folderNote = null,
  dialogOpen = false,
  route,
  wide,
  snapshot,
  link,
  capsStore = null,
  folderChanges = null,
  onRegisterRefresh = null,
  onScreenRefresh = null,
  onRegisterPopState = null,
  nodeInfo,
  tools,
  allowedSet,
  settings,
  deviceNoun,
  thumbCache,
  musicController = null,
  musicState = null,
  filesState,
  filesActions,
  wakePendingSet = null,
  onRefreshFleet,
  onEnsureAwake,
  onRequestConfirm,
  onToast,
}) {
  const machines = snapshot?.machines || [];
  const technical = Boolean(settings?.technical);
  const localNode = nodeInfo?.node || machines.find((m) => m.reachable)?.name || null;
  // A move or delete can end after the person went elsewhere. What follows it is about the place they are at.
  const routeRef = useRef(route);
  routeRef.current = route;
  const sheetRef = useRef(null);
  sheetRef.current = filesState.sheet;
  // Gone from the screen, this view has no place of its own that late work could change.
  useEffect(() => () => {
    routeRef.current = null;
    sheetRef.current = null;
  }, []);

  // Determine active machine/folder for wide split detail when on `#/files`.
  const defaultWideMachine = link?.mockFlags?.has('emptyright') ? null : shownName;
  const activeFolderMachine =
    route.view === 'folder' ? route.machine : wide && route.view === 'home' ? defaultWideMachine : null;
  const activeFolderPath = route.view === 'folder' ? route.path || '~' : '~';
  const activeMachineObj = activeFolderMachine
    ? machines.find((m) => m.name === activeFolderMachine) || null
    : null;
  // What is selected are paths, which another machine can have too. A new address ends it by itself.
  const selectedOn = useRef(null);
  useLayoutEffect(() => {
    const on = route.view === 'home' ? activeFolderMachine : null;
    if (on && selectedOn.current && selectedOn.current !== on && filesState.selecting) filesActions.endSelect();
    selectedOn.current = on;
  }, [route.view, activeFolderMachine]);
  const noSuchMachine =
    !activeMachineObj && machines.length > 0 && activeFolderMachine !== PENDING_LOCAL_MACHINE_NAME;
  const viewerMachine = route.viewer?.machine || null;
  const searchMachine = route.view === 'search' ? route.machine || null : null;

  const { caps: localCaps, entry: localEntry } = useMachineCaps(capsStore, localNode, {
    fallbackTools: tools,
    fallbackAllowedSet: allowedSet,
    link,
    enabled: Boolean(localNode),
  });
  // Favourites are kept on this machine, so a star also needs what may be done here.
  const keepsFavourites = Boolean(localCaps.hasFavWrite);
  const {
    caps: ownFolderCaps,
    entry: folderCapsEntry,
    missing: folderMissing,
  } = useMachineCaps(capsStore, activeFolderMachine, {
    fallbackTools: tools,
    fallbackAllowedSet: allowedSet,
    link,
    enabled: Boolean(activeFolderMachine && (!activeMachineObj || activeMachineObj.reachable)),
  });
  const folderCaps = useMemo(() => withFavourites(ownFolderCaps, keepsFavourites), [ownFolderCaps, keepsFavourites]);
  const { caps: ownViewerCaps, entry: viewerCapsEntry } = useMachineCaps(capsStore, viewerMachine, {
    fallbackTools: tools,
    fallbackAllowedSet: allowedSet,
    link,
    enabled: Boolean(viewerMachine),
  });
  const viewerCaps = useMemo(() => withFavourites(ownViewerCaps, keepsFavourites), [ownViewerCaps, keepsFavourites]);
  const { caps: scopedSearchCaps } = useMachineCaps(capsStore, searchMachine, {
    fallbackTools: tools,
    fallbackAllowedSet: allowedSet,
    link,
    enabled: Boolean(searchMachine),
  });

  // Effective capabilities for the currently active view/dock.
  const activeSearchCaps = useMemo(() => {
    if (searchMachine) return scopedSearchCaps;
    if (!capsStore) return localCaps;
    const online = machines.filter((m) => m.reachable);
    const knownOnline = online.filter((m) => capsStore.isKnown(m.name));
    if (knownOnline.length === 0) return localCaps;
    const anyFindFilters = knownOnline.some((m) => capsStore.fileCapabilities(m.name).hasFindFilters);
    const anyFindEnhanced = knownOnline.some((m) => capsStore.fileCapabilities(m.name).hasFindEnhanced);
    return {
      ...localCaps,
      known: true,
      hasFindEnhanced: anyFindEnhanced,
      hasFindFilters: anyFindFilters,
    };
  }, [searchMachine, scopedSearchCaps, capsStore, localCaps, machines]);

  const dockCaps =
    route.view === 'search'
      ? activeSearchCaps
      : activeFolderMachine
        ? folderCaps
        : localCaps;

  const [favourites, setFavourites] = useLastSaid(lastFavourites, localNode, NONE);
  const [syncFolders, setSyncFolders] = useLastSaid(lastSyncFolders, localNode, NONE);
  const favouritesLoaded = favourites !== NONE;
  const [readErrors, setReadErrors] = useState({});
  const setReadError = (list, error) => setReadErrors((prev) => ({ ...prev, [list]: error }));
  const [recentFiles, setRecentFiles] = useState(() => readRecentFiles(safeStorage()));
  const [missingRecents, setMissingRecents] = useState(() => new Set());
  /** What the folder that was open last holds, and on which machine. */
  const [folder, setFolder] = useState({ machine: null, entries: [] });
  const folderEntries = folder.entries;
  const [resolvedFolderPath, setResolvedFolderPath] = useState(route.path || '~');
  const [folderSummary, setFolderSummary] = useState({ totalCount: null, totalExact: true, partial: false });
  const [wideSearchSummary, setWideSearchSummary] = useState({ count: 0, machineCount: 0 });
  const [reloadToken, setReloadToken] = useState(0);
  const [viewerEntryCache, setViewerEntryCache] = useState(null);
  const migratedFavNodeRef = useRef(null);
  const peerFavCacheRef = useRef(new Map());
  const favLoadSeqRef = useRef(0);
  const favBusyRef = useRef(new Set());
  const syncLoadSeqRef = useRef(0);
  const searchPathChangedRef = useRef(null);
  const recentStatCacheRef = useRef(new Map());
  const machinesRef = useRef(machines);
  machinesRef.current = machines;
  const [returnTarget, setReturnTarget] = useState(null);
  const returnTokenRef = useRef(0);
  const viewerTrackRef = useRef({ machine: null, openedPath: null, currentPath: null });
  const prevFolderRef = useRef({ machine: null, path: null });

  // Keep the file path, not a row element that can disappear during a layout
  // switch. A dialog temporarily owns focus, including while its opener remounts.
  const focusedFile = useRef(null);
  // The folder browser remounts at the split-view breakpoint. Keep both ends of a range.
  const selectionAnchor = useRef(null);
  useLayoutEffect(() => {
    focusedFile.current = null;
    selectionAnchor.current = null;
    if (!activeFolderMachine) return;
    function rememberFocus(e) {
      if (!e.target.closest('[role="dialog"],dialog,.scrim,.folder-retry,.nav a')) focusedFile.current = e.target.dataset.entryPath;
    }
    document.addEventListener('focusin', rememberFocus);
    return () => document.removeEventListener('focusin', rememberFocus);
  }, [activeFolderMachine, activeFolderPath]);

  useLayoutEffect(() => {
    const path = focusedFile.current;
    if (!path || (!dialogOpen && document.activeElement !== document.body)) return;
    // Keep the opener mounted behind a dialog across layout changes, so the
    // next shortcut has a focus target as soon as the dialog closes.
    const row = document.querySelector(`main a[data-entry-path="${CSS.escape(path)}"]`);
    if (row) {
      if (!dialogOpen) row.focus();
    } else {
      setReturnTarget({ machine: activeFolderMachine, path, focus: !dialogOpen, restoreOnly: true, token: ++returnTokenRef.current });
    }
  }, [wide, dialogOpen]);

  // Track viewer open/sibling-swipe/close so closing the viewer scrolls back to the file we ended
  // on (even when swiping far down a virtualized folder list).
  useEffect(() => {
    const prev = viewerTrackRef.current;
    if (route.viewer) {
      if (!prev.currentPath || prev.machine !== route.viewer.machine) {
        viewerTrackRef.current = {
          machine: route.viewer.machine,
          openedPath: route.viewer.path,
          currentPath: route.viewer.path,
        };
      } else {
        viewerTrackRef.current = {
          ...prev,
          currentPath: route.viewer.path,
        };
      }
      return;
    }
    if (prev.currentPath) {
      const closed = prev;
      viewerTrackRef.current = { machine: null, openedPath: null, currentPath: null };
      if (closed.machine && closed.machine === activeFolderMachine) {
        const swipedToOther = closed.currentPath !== closed.openedPath;
        returnTokenRef.current += 1;
        setReturnTarget({
          machine: closed.machine,
          path: closed.currentPath,
          onlyIfOffscreen: !swipedToOther,
          token: returnTokenRef.current,
        });
      }
    }
  }, [route.viewer?.machine, route.viewer?.path, activeFolderMachine]);

  // Returning from a subfolder (`dir/Sub` -> `dir`) scrolls `dir/Sub` into view if off-screen.
  useEffect(() => {
    const prev = prevFolderRef.current;
    const curMachine = activeFolderMachine || null;
    const curPath = activeFolderPath || null;
    prevFolderRef.current = { machine: curMachine, path: curPath };
    if (
      prev.machine &&
      curMachine === prev.machine &&
      prev.path &&
      curPath &&
      prev.path !== curPath
    ) {
      const parentOfPrev = parentFilePath(prev.path);
      if (
        parentOfPrev &&
        (parentOfPrev === curPath || (curPath === '~' && parentOfPrev === resolvedFolderPath))
      ) {
        returnTokenRef.current += 1;
        setReturnTarget({
          machine: curMachine,
          path: prev.path,
          onlyIfOffscreen: true,
          token: returnTokenRef.current,
        });
      }
    }
  }, [activeFolderMachine, activeFolderPath, resolvedFolderPath]);

  useEffect(() => {
    setResolvedFolderPath(activeFolderPath || '~');
    setFolderSummary({ totalCount: null, totalExact: true, partial: false });
  }, [activeFolderMachine, activeFolderPath]);

  useEffect(() => {
    setRecentFiles(readRecentFiles(safeStorage()));
  }, [localNode]);

  const mergePeerFavourites = useCallback((baseList, peerMachine, peerEntries) => {
    if (!Array.isArray(peerEntries)) return baseList;
    const byId = new Map(peerEntries.map((e) => [e.id, e]));
    const byPath = new Map(peerEntries.map((e) => [e.path, e]));
    const matchedPeerIds = new Set();
    const updated = [];
    let unmatched = false;
    for (const item of baseList) {
      if (item.machine !== peerMachine) {
        updated.push(item);
        continue;
      }
      const match = byId.get(item.id) || byPath.get(item.path);
      if (match) {
        matchedPeerIds.add(match.id);
        updated.push({
          ...item,
          id: match.id || item.id,
          path: match.path || item.path,
          exists: match.exists,
          gone: match.gone,
        });
      } else {
        unmatched = true;
        updated.push(item);
      }
    }
    // Include any entry the peer followed to a fresh id/path not yet merged back to localNode. The
    // old one is still listed here then. Otherwise the peer has not heard yet that it was removed.
    for (const peerItem of unmatched ? peerEntries : []) {
      if (!matchedPeerIds.has(peerItem.id) && peerItem.machine === peerMachine) {
        updated.push(peerItem);
      }
    }
    return updated;
  }, []);

  /** Asks again what this machine can do. Why it did not answer is kept with what is known of it. */
  const learnLocalNode = useCallback(
    () => Promise.resolve(capsStore?.ensure(localNode)).then(() => {}, () => {}),
    [capsStore, localNode],
  );

  const loadFavourites = useCallback(
    ({ forcePeers = false } = {}) => {
      if (!localNode) return Promise.resolve();
      // Not known yet is not "has none". Once the machine says what it can do, this runs again.
      if (!localCaps.known) return learnLocalNode();
      const seq = ++favLoadSeqRef.current;
      if (!localCaps.hasFav) {
        setReadError('favourites', null);
        setFavourites([]);
        return Promise.resolve();
      }
      if (forcePeers) {
        peerFavCacheRef.current.clear();
      }
      const req = capsStore
        ? capsStore.call('fav.list', {}, { on: localNode }).then((r) => r.value)
        : link.call('fav.list', {}, { on: localNode });
      return req
        .then(async (res) => {
          if (seq !== favLoadSeqRef.current) return;
          setReadError('favourites', null);
          const rawEntries = Array.isArray(res?.entries) ? res.entries : [];
          let normalized = isRealMachineName(localNode)
            ? normalizeFavouritesMachine(rawEntries, localNode)
            : rawEntries;

          // Apply any cached per-machine peer results immediately so rows don't flicker.
          for (const [peerMachine, cachedEntries] of peerFavCacheRef.current.entries()) {
            const mObj = (machinesRef.current || []).find((m) => m.name === peerMachine);
            if (mObj?.reachable) {
              normalized = mergePeerFavourites(normalized, peerMachine, cachedEntries);
            }
          }
          setFavourites(normalized);

          if (
            isRealMachineName(localNode) &&
            localCaps.hasFavWrite &&
            migratedFavNodeRef.current !== localNode &&
            rawEntries.some((e) => e?.machine === 'local' || e?.machine === PENDING_LOCAL_MACHINE_NAME)
          ) {
            migratedFavNodeRef.current = localNode;
            const outcome = await migrateLocalFavouritesOnNode({
              entries: rawEntries,
              realNodeName: localNode,
              link,
              localNode,
              canWrite: true,
            });
            if (outcome.migrated && seq === favLoadSeqRef.current) {
              const refreshed = await (capsStore
                ? capsStore.call('fav.list', {}, { on: localNode }).then((r) => r.value)
                : link.call('fav.list', {}, { on: localNode })
              ).catch(() => null);
              if (Array.isArray(refreshed?.entries) && seq === favLoadSeqRef.current) {
                normalized = normalizeFavouritesMachine(refreshed.entries, localNode);
                setFavourites(normalized);
              }
            }
          }

          // Background per-machine fav.list for each other reachable machine that has favourites.
          const reachableMap = new Map((machinesRef.current || []).map((m) => [m.name, Boolean(m.reachable)]));
          const peerMachines = [
            ...new Set(
              normalized
                .map((e) => e.machine)
                .filter((m) => m && m !== localNode && reachableMap.get(m) === true),
            ),
          ];
          const toFetch = peerMachines.filter((m) => forcePeers || !peerFavCacheRef.current.has(m));
          if (toFetch.length > 0) {
            runWithConcurrency(toFetch, PEER_FAV_CONCURRENCY, async (peerMachine) => {
              try {
                const peerRes = capsStore
                  ? await capsStore.call('fav.list', { machine: peerMachine }, { on: peerMachine }).then((r) => r.value)
                  : await link.call('fav.list', { machine: peerMachine }, { on: peerMachine });
                if (seq !== favLoadSeqRef.current) return;
                const peerEntries = Array.isArray(peerRes?.entries) ? peerRes.entries : [];
                peerFavCacheRef.current.set(peerMachine, peerEntries);
                setFavourites((prev) => mergePeerFavourites(prev, peerMachine, peerEntries));
              } catch {
                // Unreachable or older peer: leave entries as-is (no missing state).
              }
            });
          }
        })
        .catch((err) => {
          if (seq === favLoadSeqRef.current) setReadError('favourites', err);
        });
    },
    [learnLocalNode, localCaps.known, localCaps.hasFav, localCaps.hasFavWrite, capsStore, link, localNode, mergePeerFavourites],
  );

  const loadSyncFolders = useCallback(() => {
    if (!localNode) return Promise.resolve();
    if (!localCaps.known) return learnLocalNode();
    const seq = ++syncLoadSeqRef.current;
    if (!localCaps.hasSync) {
      setReadError('sync', null);
      setSyncFolders([]);
      return Promise.resolve();
    }
    const req = capsStore
      ? capsStore.call('sync.list', {}, { on: localNode }).then((r) => r.value)
      : link.call('sync.list', {}, { on: localNode });
    return req.then(
      (res) => {
        if (seq !== syncLoadSeqRef.current) return;
        setReadError('sync', null);
        setSyncFolders(Array.isArray(res?.folders) ? res.folders : []);
      },
      (err) => {
        if (seq === syncLoadSeqRef.current) setReadError('sync', err);
      },
    );
  }, [learnLocalNode, localCaps.known, localCaps.hasSync, capsStore, link, localNode]);

  useEffect(() => {
    loadFavourites();
    loadSyncFolders();
  }, [loadFavourites, loadSyncFolders]);

  useReadAgain((machine) => (machine === localNode ? loadSyncFolders() : null));

  // One that has come on since can say which of its favourites are gone.
  const onNames = machines.filter((m) => m.reachable).map((m) => m.name).join('\n');
  const heardNames = useRef(onNames);
  useEffect(() => {
    if (heardNames.current === onNames) return;
    heardNames.current = onNames;
    if (favouritesLoaded) loadFavourites();
  }, [onNames]);

  const shownReadErrors =
    !localCaps.known && localEntry?.error ? { favourites: localEntry.error, sync: localEntry.error } : readErrors;
  const retryRead = () => {
    loadFavourites();
    loadSyncFolders();
  };

  const refreshFilesHome = useCallback(async () => {
    recentStatCacheRef.current.clear();
    setRecentFiles(readRecentFiles(safeStorage()));
    await Promise.all([
      loadFavourites({ forcePeers: true }),
      loadSyncFolders(),
      onRefreshFleet ? onRefreshFleet({ forceOffline: true }) : Promise.resolve(),
    ]);
  }, [loadFavourites, loadSyncFolders, onRefreshFleet]);

  const markRecentNotFound = useCallback((machine, path) => {
    if (!machine || !path) return;
    const key = `${machine}\0${path}`;
    recentStatCacheRef.current.set(key, { missing: true, at: Date.now() });
    setMissingRecents((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
  }, []);

  const checkRecentsMissing = useCallback(
    (items) => {
      if (!Array.isArray(items) || items.length === 0) return;
      const reachableMap = new Map((machinesRef.current || []).map((m) => [m.name, Boolean(m.reachable)]));
      const now = Date.now();
      const byMachine = new Map();
      for (const item of items) {
        if (!item?.machine || !item?.path) continue;
        if (reachableMap.has(item.machine) && !reachableMap.get(item.machine)) continue;
        const key = `${item.machine}\0${item.path}`;
        const cached = recentStatCacheRef.current.get(key);
        if (cached && now - cached.at < RECENT_STAT_CACHE_TTL_MS) {
          if (cached.missing) {
            setMissingRecents((prev) => {
              if (prev.has(key)) return prev;
              const next = new Set(prev);
              next.add(key);
              return next;
            });
          }
          continue;
        }
        if (!byMachine.has(item.machine)) byMachine.set(item.machine, []);
        byMachine.get(item.machine).push(item);
      }
      for (const [mName, list] of byMachine.entries()) {
        runWithConcurrency(list, RECENT_STAT_CONCURRENCY_PER_MACHINE, async (item) => {
          const key = `${item.machine}\0${item.path}`;
          try {
            const asked = (capsStore || link).call('fs.stat', { path: item.path }, { on: mName });
            const stat = capsStore ? (await asked).value : await asked;
            recentStatCacheRef.current.set(key, { missing: false, at: Date.now(), size: stat?.size, mtime: stat?.mtime });
            setMissingRecents((prev) => {
              if (!prev.has(key)) return prev;
              const next = new Set(prev);
              next.delete(key);
              return next;
            });
          } catch (err) {
            // Only file not_found means missing; denied/unreachable/unpaired must never mark a row missing.
            if (isFileNotFoundError(err)) {
              recentStatCacheRef.current.set(key, { missing: true, at: Date.now() });
              setMissingRecents((prev) => {
                if (prev.has(key)) return prev;
                const next = new Set(prev);
                next.add(key);
                return next;
              });
            }
          }
        });
      }
    },
    [capsStore, link],
  );

  /** A recent file as its machine last described it here. What was noted when it was opened may be long past. */
  const asItIsNow = useCallback((item) => {
    const seen = recentStatCacheRef.current.get(`${item.machine}\0${item.path}`);
    const fresh = seen && Date.now() - seen.at < RECENT_STAT_CACHE_TTL_MS ? seen : null;
    return { ...item, size: fresh?.size ?? null, mtime: fresh?.mtime ?? null };
  }, []);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    // In a wide window the home screen is on the left, and the folder beside it refreshes itself.
    if ((route.view === 'home' && !wide) || route.view === 'favourites' || route.view === 'recent') {
      return onRegisterRefresh(refreshFilesHome);
    }
    return undefined;
  }, [onRegisterRefresh, wide, route.view, refreshFilesHome]);

  // Share caps & current folder metadata with shell header/dock.
  useEffect(() => {
    filesActions.setMeta({
      caps: dockCaps,
      machine: activeFolderMachine,
      resolvedPath: resolvedFolderPath,
      entries: folderEntries,
      partial: folderSummary.partial,
      syncFolders,
    });
  }, [dockCaps, activeFolderMachine, resolvedFolderPath, folderEntries, folderSummary.partial, syncFolders]);

  const navigateHref = useCallback(
    (href) => {
      filesActions.pushHref(href);
    },
    [filesActions],
  );

  const navigateFolder = useCallback(
    (machine, dirPath) => {
      navigateHref(routeHref({ section: 'files', view: 'folder', machine, path: dirPath }));
    },
    [navigateHref],
  );

  const openFile = useCallback(
    (machine, entry, siblings = null, moreSiblings = false) => {
      const nextRecent = recordRecentFile(safeStorage(), {
        machine,
        path: entry.path,
        name: entry.name || baseFileName(entry.path),
        kind: entry.kind || 'file',
        category: entry.category || entryCategory(entry),
        size: entry.size,
        mtime: entry.mtime,
      });
      // Its folder may know more by now, and it may change while it is open.
      recentStatCacheRef.current.delete(`${machine}\0${entry.path}`);
      setRecentFiles(nextRecent);
      const isInFolder = folder.machine === machine && folder.entries.some((e) => e.path === entry.path);
      setViewerEntryCache({ machine, entry, siblings: siblings || (isInFolder ? folder.entries : [entry]), moreSiblings });
      navigateHref(routeHref({ ...route, viewer: { machine, path: entry.path } }));
    },
    [route, folder, navigateHref],
  );

  const machineCapsFor = useCallback(
    (machine) => {
      if (capsStore && machine) {
        return withFavourites(capsStore.fileCapabilities(machine, { fallbackAllowedSet: allowedSet }), keepsFavourites);
      }
      return folderCaps;
    },
    [capsStore, allowedSet, folderCaps, keepsFavourites],
  );

  /** Shows a favourite as it is now, or that `before` is none any more. */
  const showFavourite = useCallback((now, before = null) => {
    // The list that is being read may be older than this change.
    favLoadSeqRef.current += 1;
    setFavourites((prev) => {
      if (!now) return prev.filter((f) => f !== before && f.id !== before?.id);
      return prev.some((f) => f.id === now.id)
        ? prev.map((f) => (f.id === now.id ? { ...f, ...now } : f))
        : [now, ...prev.filter((f) => f.id !== before?.id)];
    });
  }, [setFavourites]);

  /**
   * Calls `tool` on a favourite that is to go. One that is not found may be there under a new id, if it
   * was taken away and added again elsewhere. Only one that is not listed any more is gone: null.
   */
  const takeAway = useCallback(
    async (tool, { id, machine, path }, args = {}) => {
      const call = (now) => link.call(tool, { id: now, ...args }, { on: localNode });
      try {
        return await call(id);
      } catch (error) {
        if (error?.code !== 'not_found') throw error;
        const listed = await link.call('fav.list', {}, { on: localNode });
        const now = normalizeFavouritesMachine(listed?.entries || [], localNode).find((f) => f.machine === machine && f.path === path);
        return now ? call(now.id) : null;
      }
    },
    [link, localNode],
  );

  /** One change at a time for each file. `change` gives the words for it, and the favourite as it is now or null. */
  const changeFavourite = useCallback(
    async (machine, entry, fallback, change) => {
      const key = `${machine}\0${entry.path}`;
      if (favBusyRef.current.has(key)) return;
      favBusyRef.current.add(key);
      try {
        const before = favourites.find((f) => f.machine === machine && f.path === entry.path);
        const [said, now] = await change(before);
        showFavourite(now, before);
        onToast?.(said);
      } catch (err) {
        const why = plainErrorMessage(err, fallback, { technical, deviceNoun });
        onToast?.(err?.unsure ? `${entry.name || baseFileName(entry.path)}: ${why}` : why, { tone: 'error' });
      } finally {
        favBusyRef.current.delete(key);
        loadFavourites({ forcePeers: true });
      }
    },
    [favourites, loadFavourites, showFavourite, onToast, technical, deviceNoun],
  );

  const toggleStar = useCallback(
    (machine, entry) =>
      changeFavourite(machine, entry, 'Could not update favourite.', async (existing) => {
        const name = entry.name || baseFileName(entry.path);
        if (existing) {
          await takeAway('fav.remove', existing);
          return [`Removed ${name} from Favourites.`, null];
        }
        const { entry: now } = await link.call('fav.add', { machine, path: entry.path, kind: favouriteKind(entry), pinned: false }, { on: localNode });
        return [`Starred ${name}.`, now];
      }),
    [changeFavourite, takeAway, link, localNode],
  );

  const togglePin = useCallback(
    (machine, entry) =>
      changeFavourite(machine, entry, 'Could not update pin.', async (existing) => {
        const label = existing?.label || entry.name || folderDisplayName(entry.path);
        if (existing?.pinned) {
          const res = await takeAway('fav.set', existing, { pinned: false });
          return [`Unpinned ${label}.`, res?.entry || null];
        }
        const { entry: now } = await link.call('fav.add', { machine, path: entry.path, kind: favouriteKind(entry), pinned: true }, { on: localNode });
        return [`Pinned ${label} to Files.`, now];
      }),
    [changeFavourite, takeAway, link, localNode],
  );

  /**
   * Stars everything. It never takes a star away, and what has one already is asked for too: it
   * stays as it is, and its star may have been taken away elsewhere.
   */
  async function starAll(machine, items) {
    let added = 0;
    let error = null;
    for (const item of items) {
      try {
        const { entry: now } = await link.call('fav.add', { machine, path: item.path, kind: favouriteKind(item), pinned: false }, { on: localNode });
        showFavourite(now);
        added += 1;
      } catch (err) {
        error ||= err;
        if (err?.code === 'unreachable' || err?.code === 'timeout') break;
      }
    }
    if (added > 0) loadFavourites({ forcePeers: true });
    const what = items.length === 1 ? items[0].name : `${items.length} items`;
    if (!error) onToast?.(`Starred ${what}.`);
    else {
      const why = plainErrorMessage(error, '', { technical, deviceNoun });
      const done = added > 0 ? `Starred ${added} of ${what}.` : error.unsure ? `${what}:` : `Could not star ${what}.`;
      onToast?.(`${done} ${why}`.trim(), { tone: 'error' });
    }
  }

  const openFindItForMissing = useCallback(
    async (machineName, targetPath) => {
      const asked = sheetRef.current;
      const searchRoot = await findNearestExistingParent(link, machineName, targetPath);
      // Whoever closed the sheet meanwhile does not want to be taken anywhere.
      if (sheetRef.current !== asked) return;
      navigateHref(buildFindItHref(machineName, targetPath, { searchRoot }));
    },
    [link, navigateHref],
  );

  const openMissingFavSheet = useCallback(
    (item) => {
      if (!item) return;
      const label = item.label || baseFileName(item.path);
      const showFindIt = item.gone !== 'bin' && item.gone !== 'volume';
      filesActions.openSheet({
        kind: 'missing',
        title: label,
        subtitle: missingReasonSubtitle(item),
        showFindIt,
        removeLabel: 'Remove from favourites',
        onFindIt: showFindIt ? () => openFindItForMissing(item.machine, item.path) : null,
        onRemove: keepsFavourites ? () => toggleStar(item.machine, { path: item.path, name: label }) : null,
      });
    },
    [filesActions, openFindItForMissing, toggleStar, keepsFavourites],
  );

  const openMissingRecentSheet = useCallback(
    (item) => {
      if (!item) return;
      const label = item.name || baseFileName(item.path);
      filesActions.openSheet({
        kind: 'missing',
        title: label,
        subtitle: missingReasonSubtitle({ machine: item.machine }),
        showFindIt: true,
        removeLabel: 'Remove from Recent',
        onFindIt: () => openFindItForMissing(item.machine, item.path),
        onRemove: () => {
          removePathFromRecents(safeStorage(), item.machine, item.path, false);
          setRecentFiles(readRecentFiles(safeStorage()));
        },
      });
    },
    [filesActions, openFindItForMissing],
  );

  const startDownload = useCallback(
    async (machine, items) => {
      const targetCaps = machineCapsFor(machine);
      if (!targetCaps.hasDownload || typeof link?.download !== 'function') return;
      const list = Array.isArray(items) ? items.filter((i) => i.kind !== 'dir') : [items];
      if (list.length === 0) return;
      let firstError = null;
      const results = await Promise.all(
        list.map((item) =>
          link
            .download({
              machine,
              path: item.path,
              name: item.name || baseFileName(item.path),
              size: item.size,
              mime: item.mime,
            })
            .catch((err) => {
              if (!firstError) firstError = err;
              return null;
            }),
        ),
      );
      const started = results.filter(Boolean);
      const transferIds = started.map((r) => r?.id).filter(Boolean);
      if (onToast) {
        if (started.length === 0) {
          if (firstError) {
            onToast(plainErrorMessage(firstError, 'Could not start download.', { technical, deviceNoun }), { tone: 'error' });
          }
          return;
        }
        onToast(
          (firstError
            ? `Downloading ${started.length} of ${list.length} items. ${plainErrorMessage(firstError, '', { technical, deviceNoun })}`.trim()
            : list.length === 1
              ? `Downloading ${list[0].name || baseFileName(list[0].path)}.`
              : `Downloading ${list.length} items.`) + (items.length > list.length ? ' Folders are not included.' : ''),
          {
            // The browser keeps its own list of downloads; they are not in Activity.
            ...(link?.kind === 'http' ? {} : { actionLabel: 'Activity', actionHref: '#/activity' }),
            tone: firstError ? 'error' : null,
            summary: 'Downloading',
            transferIds,
          },
        );
      }
    },
    [machineCapsFor, link, onToast, technical, deviceNoun],
  );

  const startUpload = useCallback(
    (machine, dir) => {
      const targetCaps = machineCapsFor(machine);
      if (!targetCaps.hasUpload || typeof link?.upload !== 'function') return;
      link
        .upload({ machine, dir })
        .then((res) => {
          if (!res) return;
          const transferIds =
            Array.isArray(res.ids) && res.ids.length > 0
              ? res.ids.filter(Boolean)
              : res.id
                ? [res.id]
                : [];
          if (onToast) {
            onToast(`Uploading to ${shortName(machine)}.`, {
              actionLabel: 'Activity',
              actionHref: '#/activity',
              summary: `Uploading to ${shortName(machine, 24)}`,
              transferIds,
            });
          }
        })
        .catch((err) => {
          if (onToast && err?.code !== 'cancelled') {
            onToast(
              plainErrorMessage(err, `Could not upload to ${machine}.`, { technical, deviceNoun }),
              { tone: 'error' },
            );
          }
        });
    },
    [machineCapsFor, link, onToast, technical, deviceNoun],
  );

  const startOpenExternally = useCallback(
    (machine, entry) => {
      const targetCaps = machineCapsFor(machine);
      if (!targetCaps.hasOpenExternally || typeof link?.openExternally !== 'function') {
        return Promise.resolve(null);
      }
      return link.openExternally({
        machine,
        path: entry.path,
        name: entry.name || baseFileName(entry.path),
        size: entry.size,
        mime: entry.mime,
      });
    },
    [machineCapsFor, link],
  );

  // Shows a file or folder on this computer in the file manager (desktop app only).
  const revealLocalEntry = useCallback(
    (machine, entry) => {
      if (typeof link?.revealLocalFile !== 'function') return;
      link.revealLocalFile({ machine, path: entry.path }).catch((err) => {
        onToast(
          plainErrorMessage(err, "Couldn't show this in its folder.", { technical, deviceNoun }),
          { tone: 'error' },
        );
      });
    },
    [link, onToast, technical, deviceNoun],
  );

  const requestDelete = useCallback(
    (machine, items, nextFocus) => {
      const targetCaps = machineCapsFor(machine);
      if (!targetCaps.hasRemove || !onRequestConfirm || !items?.length) return;
      const single = items.length === 1 ? items[0] : null;
      const label = single ? single.name || baseFileName(single.path) : `${items.length} items`;
      const parent = parentFilePath(items[0].path);
      const location = parent && items.every(item => parentFilePath(item.path) === parent)
        ? `${formatPathForDisplay(parent)} on ${shortName(machine)}`
        : shortName(machine);
      // Confirm can be retried after a partial failure. Never delete a completed path twice.
      const removedPaths = new Set();
      let removing = null;
      const remainingLabel = () => {
        const left = items.length - removedPaths.size;
        if (!removedPaths.size || !left) return label;
        return left === 1 ? baseFileName(items.at(-1).path) : `${left} remaining items`;
      };
      const fromFolder = machine === activeFolderMachine && parent === resolvedFolderPath;
      let stale = false;
      const request = {
        // A refresh can invalidate a pending confirmation, including after a partial failure.
        onListing(node, path, entries) {
          if (!fromFolder || stale) return;
          const kinds = new Map(entries.map(entry => [entry.path, entry.kind]));
          if (node === machine && path === parent &&
              items.every(item => removedPaths.has(item.path) || item.path === removing || (kinds.has(item.path) && kinds.get(item.path) === item.kind))) return;
          stale = true;
          filesActions.closeConfirm();
          onToast?.('Folder changed. Review the remaining files before deleting.', { tone: 'error' });
        },
        get title() { return `Delete ${remainingLabel()}?`; },
        get doing() { return `Deleting ${remainingLabel()} from ${machine}`; },
        get summary() { return `Remove ${remainingLabel()} from ${location}. This cannot be undone.`; },
        tool: 'fs.remove',
        targetName: machine,
        args: single ? { path: single.path, recursive: single.kind === 'dir' } : {},
        effect: 'destroy',
        confirmLabel: 'Delete',
        danger: true,
        // While it goes on without its sheet, nothing offers to delete the same files again.
        onLeft: filesActions.endSelect,
        canDryRun: Boolean(single),
        async onDryRun() {
          if (capsStore) {
            const res = await capsStore.call(
              'fs.remove',
              { path: single.path, recursive: single.kind === 'dir', dry_run: true },
              { on: machine, optional: ['recursive'] },
            );
            return res.value;
          }
          return link.call('fs.remove', { path: single.path, recursive: single.kind === 'dir', dry_run: true }, { on: machine });
        },
        async onConfirm() {
          const storage = safeStorage();
          for (let idx = 0; idx < items.length; idx += 1) {
            if (stale) return;
            const item = items[idx];
            if (removedPaths.has(item.path)) continue;
            const parent = parentFilePath(item.path) || '~';
            const name = item.name || baseFileName(item.path);
            const args = { path: item.path, recursive: item.kind === 'dir' };
            removing = item.path;
            try {
              await (capsStore
                ? capsStore.call('fs.remove', args, { on: machine, optional: ['recursive'] })
                : link.call('fs.remove', args, { on: machine })
              ).catch((err) => {
                // Someone else was faster, or the same was asked twice. Either way it is gone.
                if (!isFileNotFoundError(err)) throw err;
              });
            } catch (err) {
              if (removedPaths.size) {
                setRecentFiles(readRecentFiles(storage));
                loadFavourites({ forcePeers: true });
              }
              if (err?.code !== 'timeout' && err?.code !== 'unreachable') {
                removing = null;
                folderChanges?.changed(machine, parent, { reason: 'delete', removedPaths });
                throw single ? err : { ...err, message: `${name}: ${err.message}` };
              }
              // The machine may have deleted the file before the reply was lost.
              // Refresh and require a new confirmation instead of replaying this batch.
              folderChanges?.changed(machine, parent, { reason: 'delete' });
              onToast?.(`It is not known whether ${name} was deleted from ${machine}. Check the folder before trying again.`, { tone: 'error', late: true });
              return;
            }
            removedPaths.add(item.path);
            folderChanges?.changed(machine, parent, {
              throttle: idx < items.length - 1, reason: 'delete', removedPaths,
            });
            applyPathRemoved(machine, item.path, item.kind || 'file', {
              storage,
              localNode,
              isLocalMachine: link?.isLocalMachine,
              musicController,
              route: routeRef.current,
              closeViewer: filesActions.closeViewer,
            });
            searchPathChangedRef.current?.(machine, item.path, null, item.kind === 'dir');
          }
          setRecentFiles(readRecentFiles(storage));
          if (!folderChanges) setReloadToken((n) => n + 1);
          loadFavourites({ forcePeers: true });
          if (onToast) onToast(`Deleted ${label}.`);
          // It may have been closed while this took its time. Then nothing that was begun since, like
          // another sheet or another selection, is ended, and the list does not scroll.
          const isOpen = filesActions.confirmation === request;
          if (!isOpen && (filesActions.confirmation || filesActions.sheet)) return;
          const selected = [...filesActions.selectedPaths];
          if (isOpen || (selected.length > 0 && selected.every((path) => removedPaths.has(path)))) filesActions.endSelect();
          if (nextFocus && (isOpen || isInView(nextFocus))) {
            focusedFile.current = nextFocus;
            setReturnTarget({ machine, path: nextFocus, focus: true, restoreOnly: !isOpen, onlyIfOffscreen: !isOpen, token: ++returnTokenRef.current });
          }
        },
      };
      onRequestConfirm(request);
    },
    [machineCapsFor, onRequestConfirm, activeFolderMachine, resolvedFolderPath, capsStore, folderChanges, link, filesActions, route.viewer, loadFavourites, onToast, musicController, musicState],
  );

  /** The row that takes the focus once these are gone from the open folder. */
  const neighbourOf = (items) => nextAfterDelete(folderOrder(folderEntries, filesState.resolvedViewMode).ordered, items);

  // Wire bulk selection actions triggered from the shell dock.
  useEffect(() => {
    filesActions.registerHandlers({
      onBulkSend(machine, items) {
        filesActions.openSheet({ kind: 'send', sourceMachine: machine, items });
      },
      onBulkDownload(machine, items) {
        startDownload(machine, items);
        filesActions.endSelect();
      },
      onBulkStar(machine, items) {
        starAll(machine, items);
        filesActions.endSelect();
      },
      onBulkDelete(machine, items) {
        requestDelete(machine, items, neighbourOf(items));
      },
    });
  }, [filesActions, startDownload, favourites, loadFavourites, onToast, requestDelete, folderEntries, filesState.resolvedViewMode]);

  // After a move or copy within one machine: everything that points at a moved file follows it.
  function finishLocalSend(machine, result, { undone = false, focusNext = false } = {}) {
    if (result.isMove && result.moved.length > 0) {
      if (focusNext) {
        const { ordered } = folderOrder(folderEntries, filesState.resolvedViewMode);
        const next = nextAfterDelete(ordered, result.moved.map((item) => ({ path: item.from })));
        if (next) {
          focusedFile.current = next;
          setReturnTarget({ machine, path: next, focus: true, token: ++returnTokenRef.current });
        }
      }
      const storage = safeStorage();
      for (const moved of result.moved) {
        applyPathChange(machine, moved.from, moved.to, moved.kind || 'file', {
          storage,
          localNode,
          isLocalMachine: link?.isLocalMachine,
          musicController,
          route: routeRef.current,
          replaceHref: (href) => {
            window.history.replaceState(window.history.state, '', href);
            window.dispatchEvent(new HashChangeEvent('hashchange'));
          },
        });
        searchPathChangedRef.current?.(machine, moved.from, moved.to, moved.kind === 'dir');
      }
      setRecentFiles(readRecentFiles(storage));
      loadFavourites({ forcePeers: true });
    }
    if (!folderChanges) setReloadToken((n) => n + 1);
    if (!onToast || !result.message) return;
    const undoable = result.isMove && result.moved.length > 0 && !undone;
    onToast(result.message, {
      ...(result.tone ? { tone: result.tone } : {}),
      ...(undoable ? { actionLabel: 'Undo', onAction: () => undoMove(machine, result.moved) } : {}),
    });
  }

  /** Moves or copies within one machine. What takes longer than a moment says so until it is done. */
  async function sendHere(machine, { items, targetDir, isMove }, how) {
    const what = items.length === 1 ? items[0].name || baseFileName(items[0].path) : `${items.length} items`;
    const sent = sendWithinMachine({
      machine, items, targetDir, isMove, link, capsStore, folderChanges, technical, deviceNoun,
    });
    const slow = window.setTimeout(() => onToast?.(`${isMove ? 'Moving' : 'Copying'} ${what}…`, { until: sent }), 1000);
    const result = await sent;
    window.clearTimeout(slow);
    finishLocalSend(machine, result, how);
  }

  async function undoMove(machine, moved) {
    const byFolder = new Map();
    for (const item of moved) {
      const dir = parentFilePath(item.from) || '~';
      byFolder.set(dir, [...(byFolder.get(dir) || []), { path: item.to, kind: item.kind, name: baseFileName(item.to) }]);
    }
    for (const [targetDir, items] of byFolder) {
      await sendHere(machine, { items, targetDir, isMove: true }, { undone: true });
    }
  }

  const resolveDrop = (target) => {
    const machine = target.machine || activeFolderMachine;
    return { machine, path: target.path === '~' ? folderChanges?.getHome?.(machine) || '~' : target.path };
  };

  // Drag onto a folder of this machine to move it there, with Ctrl or Option to copy. Onto another
  // machine it opens Send to with that place filled in, because a transfer takes time and space.
  useFileDrag({
    enabled: Boolean(
      activeFolderMachine && (folderCaps?.hasMove || folderCaps?.hasCopy || folderCaps?.hasTransfer),
    ),
    getItems(path) {
      const entry = folderEntries.find((e) => e.path === path);
      if (!entry) return null;
      if (filesState.selecting && filesState.selectedPaths.has(path)) {
        return folderEntries.filter((e) => filesState.selectedPaths.has(e.path));
      }
      return [entry];
    },
    canDrop(target, items) {
      const to = resolveDrop(target);
      if (to.machine !== activeFolderMachine) return Boolean(folderCaps?.hasTransfer);
      return Boolean(folderCaps?.hasMove || folderCaps?.hasCopy) && canDropInto(to.path, items);
    },
    onDrop(target, items, { copy }) {
      const to = resolveDrop(target);
      if (to.machine !== activeFolderMachine) {
        filesActions.openSheet({
          kind: 'send', sourceMachine: activeFolderMachine, items, dest: to.machine, dir: to.path === '~' ? null : to.path,
        });
        return;
      }
      const isMove = folderCaps.hasMove && !(copy && folderCaps.hasCopy);
      if (filesState.selecting) filesActions.endSelect();
      sendHere(to.machine, { items, targetDir: to.path, isMove });
    },
  });

  const openItemSheet = useCallback(
    (machine, entry, { canSelect = false } = {}) => {
      if (!machine || !entry) return;
      filesActions.openSheet({ kind: 'item', machine, entry, canSelect });
    },
    [filesActions],
  );

  const handleReturnHandled = useCallback((token) => {
    setReturnTarget((cur) => (cur && cur.token === token ? null : cur));
  }, []);

  // Clear any stale return target when toggling view mode, sort, or filter so switching views
  // never unexpectedly re-scrolls to a previously viewed file.
  useEffect(() => {
    setReturnTarget(null);
  }, [filesState.viewModeOverride, filesState.sortPref.sort, filesState.sortPref.order, filesState.kindFilter]);

  // Never reuse rows or pending pages from a different machine or directory.
  const folderViewEl = activeFolderMachine
    ? html`
        <${FolderBrowser}
          key=${`${activeFolderMachine}\0${activeFolderPath}`}
          machine=${activeFolderMachine}
          machineObj=${activeMachineObj}
          unknown=${noSuchMachine}
          path=${activeFolderPath}
          link=${link}
          caps=${folderCaps}
          capsStore=${capsStore}
          capsEntry=${folderCapsEntry}
          missingFeatures=${folderMissing}
          folderChanges=${folderChanges}
          onPruneSelection=${filesActions.pruneSelection}
          onRegisterRefresh=${onRegisterRefresh}
          allowedSet=${allowedSet}
          technical=${technical}
          deviceNoun=${deviceNoun}
          favourites=${favourites}
          thumbCache=${thumbCache}
          sortPref=${filesState.sortPref}
          kindFilter=${filesState.kindFilter || ''}
          onClearKindFilter=${() => filesActions.setKindFilter?.('')}
          showHidden=${filesState.showHidden}
          selecting=${filesState.selecting}
          selectedPaths=${filesState.selectedPaths}
          folderPositions=${filesActions.folderPositions}
          dialogOpen=${dialogOpen}
          selectionAnchor=${selectionAnchor}
          focusedFile=${focusedFile}
          viewModeOverride=${filesState.viewModeOverride}
          onViewModeResolved=${(m, rPath) => filesActions.setResolvedViewMode(m, rPath)}
          onEntriesChange=${(list, rPath, loading) => {
            if (!loading) filesActions.confirmation?.onListing?.(activeFolderMachine, rPath, list);
            setFolder({ machine: activeFolderMachine, entries: list });
            setResolvedFolderPath(rPath);
          }}
          onTotalChange=${({ totalCount, totalExact, partial, resolvedPath: rPath }) => {
            setFolderSummary((prev) =>
              prev.totalCount === totalCount && prev.totalExact === totalExact && prev.partial === partial
                ? prev
                : { totalCount, totalExact, partial },
            );
            if (rPath) setResolvedFolderPath(rPath);
          }}
          onNavigateFolder=${navigateFolder}
          onOpenFile=${openFile}
          onOpenItemSheet=${openItemSheet}
          onToggleSelect=${filesActions.toggleSelect}
          onStartSelectWith=${filesActions.startSelect}
          onEndSelect=${filesActions.endSelect}
          onDelete=${requestDelete}
          onReveal=${(path, retried = false) => setReturnTarget({
            machine: activeFolderMachine, path, retried, focus: true, token: ++returnTokenRef.current,
          })}
          onRename=${(entry) => filesActions.openSheet({ kind: 'rename', machine: activeFolderMachine, entry })}
          onGoTo=${() => filesActions.openSheet({ kind: 'goTo', machine: activeFolderMachine, path: resolvedFolderPath })}
          onToggleStar=${toggleStar}
          onSendTo=${(m, items) => filesActions.openSheet({ kind: 'send', sourceMachine: m, items })}
          onEnsureAwake=${onEnsureAwake}
          wakePendingSet=${wakePendingSet}
          onRefreshFleet=${onRefreshFleet}
          onNewFolder=${(m, p) => filesActions.openSheet({ kind: 'mkdir', machine: m, parentPath: p })}
          onUpload=${startUpload}
          onGoHome=${wide ? null : () => navigateHref('#/files')}
          onOpenSearch=${(q, m, p) =>
            navigateHref(
              routeHref({
                section: 'files',
                view: 'search',
                machine: m,
                path: p,
                query: { q },
              }),
            )}
          wide=${wide}
          hideWideChrome=${wide}
          inMachine=${inMachine}
          reloadToken=${reloadToken}
          returnTarget=${returnTarget}
          onReturnHandled=${handleReturnHandled}
        />
      `
    : null;

  function renderMainContent() {
    if (route.view === 'search') {
      return html`
        <${FilesSearchView}
          route=${route}
          machines=${machines}
          favourites=${favourites}
          caps=${activeSearchCaps}
          capsStore=${capsStore}
          link=${link}
          technical=${technical}
          showHidden=${filesState.showHidden}
          thumbCache=${thumbCache}
          wide=${wide}
          onRegisterRefresh=${onRegisterRefresh}
          onRefreshFleet=${onRefreshFleet}
          pathChangedRef=${searchPathChangedRef}
          onNavigateFolder=${navigateFolder}
          onOpenFile=${openFile}
          onOpenItemSheet=${openItemSheet}
          onResultCountChange=${(summary) => {
            setWideSearchSummary(summary);
            filesActions.setSearchSummary(summary);
          }}
          onClearFilters=${() => changeSearch(route, { kinds: [], size: '', changed: '' })}
          allowedSet=${allowedSet}
          wakePendingSet=${wakePendingSet}
          onEnsureAwake=${onEnsureAwake}
        />
      `;
    }
    if (route.view === 'favourites') {
      return html`
        <${FavouritesView}
          favourites=${favourites}
          loaded=${favouritesLoaded}
          error=${shownReadErrors.favourites}
          onRetry=${retryRead}
          machines=${machines}
          technical=${technical}
          caps=${localCaps}
          onNavigateFolder=${navigateFolder}
          onOpenFile=${openFile}
          onOpenItemSheet=${openItemSheet}
          onOpenMissing=${openMissingFavSheet}
          onTogglePin=${(item) => togglePin(item.machine, { path: item.path, name: item.label })}
          onRemoveFav=${(item) => toggleStar(item.machine, { path: item.path, name: item.label })}
        />
      `;
    }
    if (route.view === 'recent') {
      return html`
        <${RecentView}
          recentFiles=${recentFiles}
          machines=${machines}
          missingRecents=${missingRecents}
          asItIsNow=${asItIsNow}
          deviceNoun=${deviceNoun}
          technical=${technical}
          onOpenFile=${openFile}
          onOpenItemSheet=${openItemSheet}
          onOpenMissing=${openMissingRecentSheet}
          onCheckRecents=${checkRecentsMissing}
        />
      `;
    }
    if (route.view === 'sync' && route.syncId) {
      return html`
        <${SyncFolderView}
          key=${route.syncId}
          syncId=${route.syncId}
          localNode=${localNode}
          machines=${machines}
          link=${link}
          technical=${technical}
          canChange=${localCaps.hasSyncWrite}
          onRegisterRefresh=${onRegisterRefresh}
          onNavigateFolder=${navigateFolder}
          onRequestConfirm=${onRequestConfirm}
          onOpenOverlay=${filesActions.openSheet}
          onCloseSync=${() => {
            setSyncFolders((now) => now.filter((f) => f.id !== route.syncId));
            goUp('#/files');
          }}
        />
      `;
    }
    if (route.view === 'folder') {
      return folderViewEl;
    }
    return html`
      <${FilesHome}
        machines=${machines}
        favourites=${favourites}
        syncFolders=${syncFolders}
        recentFiles=${recentFiles}
        caps=${localCaps}
        capsStore=${capsStore}
        link=${link}
        thumbCache=${thumbCache}
        wakePendingSet=${wakePendingSet}
        wide=${false}
        onNavigate=${navigateHref}
        onOpenFile=${openFile}
        onOpenItemSheet=${openItemSheet}
        onOpenMissingFav=${openMissingFavSheet}
        readErrors=${shownReadErrors}
        onRetryRead=${retryRead}
      />
    `;
  }

  // Viewer resolution (works both from click and after reload/deep-link).
  const viewer = route.viewer;
  // The same path on another machine is another file.
  const entryInFolder = viewer?.machine === folder.machine ? folder.entries.find((e) => e.path === viewer?.path) : null;
  const viewerEntry = useMemo(() => {
    if (!viewer) return null;
    if (entryInFolder) return entryInFolder;
    if (viewerEntryCache && viewerEntryCache.machine === viewer.machine && viewerEntryCache.entry?.path === viewer.path) {
      return viewerEntryCache.entry;
    }
    return { name: baseFileName(viewer.path), path: viewer.path, kind: 'file' };
  }, [viewer, entryInFolder, viewerEntryCache]);

  const viewerSiblings = useMemo(() => {
    if (!viewer) return [];
    if (entryInFolder) return folder.entries;
    if (viewerEntryCache && viewerEntryCache.machine === viewer.machine) return viewerEntryCache.siblings || [];
    return [];
  }, [viewer, entryInFolder, folder, viewerEntryCache]);

  const viewerHasMore =
    viewerSiblings === folderEntries ? folderSummary.partial : Boolean(viewerEntryCache?.moreSiblings);

  const viewerFav = viewer
    ? favourites.find((f) => f.machine === viewer.machine && f.path === viewer.path)
    : null;

  const currentFolderFav =
    activeFolderMachine && resolvedFolderPath
      ? favourites.find((f) => f.machine === activeFolderMachine && f.path === resolvedFolderPath)
      : null;

  const sheet = filesState.sheet;

  /** What a wide window shows around the open folder: its name, its tools and its column heads. */
  function folderBar() {
    const homePath = folderChanges?.getHome?.(activeFolderMachine) || null;
    const name = folderDisplayName(resolvedFolderPath, { technical, homePath });
    if (activeMachineObj ? !activeMachineObj.reachable : noSuchMachine) return { name };

    const hasEntries = folderEntries.length > 0;
    const bar = {
      name,
      total: folderSummary.totalCount > 0 ? formatFolderTotal(folderSummary.totalCount, folderSummary.totalExact) : null,
      heads: html`
        <${FolderHeads}
          sortPref=${filesState.sortPref}
          mode=${filesState.resolvedViewMode}
          onSort=${hasEntries ? filesActions.setSortPref : null}
          onSelect=${hasEntries ? filesActions.startSelect : null}
          selecting=${filesState.selecting}
        />
      `,
    };
    if (filesState.selecting) {
      const sum = selectionSummary(folderEntries, filesState.selectedPaths);
      const words = `selected${sum.allSizesKnown ? `, ${formatBytes(sum.totalBytes)}` : ''}`;
      bar.picked = `${sum.count} ${words}`;
      bar.tools = html`
        <div class="files-wide-tools selection-tools">
          <button type="button" class="btn icon" aria-label="Stop selecting" onClick=${filesActions.endSelect}>
            <${Icon} name="close" />
          </button>
          ${inMachine ? html`<span class="selection-count" role="status">${sum.count} <span>${words}</span></span>` : null}
          <${SelectionActions} machine=${activeFolderMachine} caps=${folderCaps} sum=${sum} filesActions=${filesActions} />
          <button type="button" class="btn small quiet" onClick=${() => filesActions.toggleSelectAll(folderEntries)}>
            ${hasEntries && sum.count === folderEntries.length ? 'Deselect all' : selectAllLabel(folderEntries.length, folderSummary.partial)}
          </button>
        </div>
      `;
      return bar;
    }
    bar.tools = html`
      <${FolderTools}
        machine=${activeFolderMachine}
        path=${resolvedFolderPath}
        crumbs=${splitFileCrumbs(activeFolderMachine, resolvedFolderPath, { technical, homePath })}
        inMachine=${inMachine}
        mode=${filesState.resolvedViewMode}
        search=${html`
          <${SearchField}
            route=${route}
            machine=${activeFolderMachine}
            path=${resolvedFolderPath}
            name=${name}
            label="Search"
            leaves=${inMachine}
            onNavigate=${navigateHref}
          />
        `}
        onNavigate=${navigateFolder}
        onMode=${filesActions.setViewModeOverride}
        onMore=${() => filesActions.openSheet({ kind: 'more', machine: activeFolderMachine, path: resolvedFolderPath })}
      />
    `;
    return bar;
  }

  /** The folder inside a machine's tab, which already has a title and a list of machines around it. */
  function renderInMachine() {
    const { tools: folderTools, heads } = folderBar();
    return html`
      ${folderTools ? html`<div class="folder-head">${folderTools}${heads}</div>` : null}
      ${folderViewEl}
    `;
  }

  function renderWideSplit() {
    const showingFolder = (route.view === 'folder' || route.view === 'home') && Boolean(activeFolderMachine);
    // Without the tools of the machine in use, its open folder says so and asks again for both.
    const folderSaysIt =
      showingFolder && activeFolderMachine === localNode && folderEntries.length === 0 && !localCaps.known && localEntry?.error;
    const leftTools = html`<${SearchField} route=${route} returns=${true} onNavigate=${navigateHref} />`;

    const leftBody = html`
      <${FilesHome}
        machines=${machines}
        favourites=${favourites}
        syncFolders=${syncFolders}
        recentFiles=${recentFiles}
        caps=${localCaps}
        capsStore=${capsStore}
        link=${link}
        thumbCache=${thumbCache}
        wakePendingSet=${wakePendingSet}
        wide=${true}
        activeView=${route.view}
        activeMachine=${activeFolderMachine}
        activeSyncId=${route.view === 'sync' ? route.syncId : null}
        onNavigate=${navigateHref}
        onOpenFile=${openFile}
        onOpenItemSheet=${openItemSheet}
        onOpenMissingFav=${openMissingFavSheet}
        readErrors=${folderSaysIt ? {} : route.view === 'favourites' ? { sync: shownReadErrors.sync } : shownReadErrors}
        onRetryRead=${retryRead}
      />
    `;

    let rightTitle = null;
    let rightFact = null;
    let rightTools = null;
    let rightLabel = null;
    let rightEmpty = null;
    let rightBody = null;

    if (route.view === 'home' && !activeFolderMachine) {
      rightEmpty = 'Choose a place on the left.';
    } else if (showingFolder) {
      const bar = folderBar();
      rightTitle = bar.name;
      rightFact = bar.picked ? html`<span class="split-fact" role="status">${bar.picked}</span>` : bar.total;
      rightTools = bar.tools;
      rightLabel = bar.heads;
      rightBody = folderViewEl;
    } else if (route.view === 'search') {
      rightTitle = 'Search';
      rightFact = wideSearchSummary.count > 0 ? `${wideSearchSummary.count}${wideSearchSummary.more ? '+' : ''} found` : null;
      // A search of every machine is typed on the left, where it began.
      rightTools = route.machine
        ? html`
            <${FolderTools}
              search=${html`
                <${SearchField}
                  route=${route}
                  machine=${route.machine}
                  name=${folderDisplayName(route.path, { technical })}
                  returns=${true}
                  onNavigate=${navigateHref}
                />
              `}
            />
          `
        : null;
      rightLabel = route.machine
        ? html`
            <nav class="where" aria-label="Search location">
              <a
                href=${routeHref({ section: 'files', view: 'folder', machine: route.machine, path: route.path || '~' })}
                onClick=${(e) => {
                  e.preventDefault();
                  navigateFolder(route.machine, route.path || '~');
                }}
              >
                ${route.machine}
              </a>
              <i aria-hidden="true">›</i>
              <span class="current">${folderDisplayName(route.path, { technical })}</span>
            </nav>
          `
        : null;
      rightBody = html`
        <${SearchChips} route=${route} caps=${activeSearchCaps} onMore=${() => filesActions.openSheet({ kind: 'filters' })} />
        ${renderMainContent()}
      `;
    } else if (route.view === 'favourites') {
      rightTitle = 'Favourites';
      rightFact =
        favourites.length > 0
          ? `${favourites.length} ${favourites.length === 1 ? 'item' : 'items'}`
          : null;
      rightBody = renderMainContent();
    } else if (route.view === 'recent') {
      rightTitle = 'Recent';
      rightFact =
        recentFiles.length > 0
          ? `${recentFiles.length} ${recentFiles.length === 1 ? 'item' : 'items'}`
          : null;
      rightBody = renderMainContent();
    } else if (route.view === 'sync' && route.syncId) {
      const sf = (syncFolders || []).find((f) => f.id === route.syncId);
      const memberCount = sf?.members?.length || 0;
      rightTitle = sf?.name || 'Synced folder';
      rightFact = memberCount > 0 ? `${memberCount} ${memberCount === 1 ? 'machine' : 'machines'}` : null;
      rightBody = renderMainContent();
    } else {
      rightEmpty = 'Choose a place on the left.';
    }

    return html`
      <${SplitView}
        leftTitle="Files"
        leftTools=${leftTools}
        leftBody=${leftBody}
        onLeftRefresh=${refreshFilesHome}
        onRightRefresh=${onScreenRefresh}
        rightTitle=${rightTitle}
        rightFact=${folderNote || rightFact}
        rightTools=${rightTools}
        rightLabel=${rightLabel}
        rightEmpty=${rightEmpty}
        rightBody=${rightBody}
      />
    `;
  }

  return html`
    <div>
      ${!wide ? renderMainContent() : inMachine ? renderInMachine() : renderWideSplit()}

      ${viewer
        ? html`
            <${FilesViewer}
              machine=${viewer.machine}
              path=${viewer.path}
              entry=${viewerEntry}
              siblings=${viewerSiblings}
              moreSiblings=${viewerHasMore}
              link=${link}
              caps=${viewerCaps}
              capsError=${viewerCapsEntry?.error}
              capsStore=${capsStore}
              musicController=${musicController}
              musicState=${musicState}
              onRegisterPopState=${onRegisterPopState}
              deviceNoun=${deviceNoun}
              technical=${technical}
              isStarred=${Boolean(viewerFav)}
              isPinned=${Boolean(viewerFav?.pinned)}
              onClose=${filesActions.closeViewer}
              onNavigateFolder=${navigateFolder}
              onNavigateHref=${navigateHref}
              onFileNotFound=${markRecentNotFound}
              onNavigateSibling=${(nextEntry) => {
                // Replace viewer URL so swiping through 20 photos doesn't require 20 backs.
                const href = routeHref({ ...route, viewer: { machine: viewer.machine, path: nextEntry.path } });
                window.history.replaceState(window.history.state, '', href);
                window.dispatchEvent(new HashChangeEvent('hashchange'));
              }}
              onToggleStar=${(item) => toggleStar(viewer.machine, item)}
              onTogglePin=${(item) => togglePin(viewer.machine, item)}
              onSendTo=${(items) => filesActions.openSheet({ kind: 'send', sourceMachine: viewer.machine, items })}
              onOpenExternally=${(item) => startOpenExternally(viewer.machine, item)}
              onRename=${(item) => filesActions.openSheet({ kind: 'rename', machine: viewer.machine, entry: item })}
              onDelete=${(items) => requestDelete(viewer.machine, items, neighbourOf(items))}
            />
          `
        : null}

      ${sheet?.kind === 'send'
        ? html`
            <${SendToSheet}
              sourceMachine=${sheet.sourceMachine}
              items=${sheet.items}
              machines=${machines}
              favourites=${favourites}
              caps=${machineCapsFor(sheet.sourceMachine)}
              capsStore=${capsStore}
              folderChanges=${folderChanges}
              allowedSet=${allowedSet}
              wakePendingSet=${wakePendingSet}
              deviceNoun=${deviceNoun}
              technical=${technical}
              link=${link}
              onEnsureAwake=${onEnsureAwake}
              onRefreshFleet=${onRefreshFleet}
              initialDest=${sheet.dest || null}
              initialDir=${sheet.dir || null}
              onSendHere=${(what) => sendHere(sheet.sourceMachine, what, { focusNext: true })}
              onStarted=${(info) => {
                filesActions.finishBulkAction();
                if (onToast && info.message) {
                  onToast(
                    info.message,
                    info.local
                      ? {}
                      : {
                          actionLabel: 'Activity',
                          actionHref: '#/activity',
                          summary: info.summary,
                          transferIds: info.transferIds,
                          transferIdsPromise: info.transferIdsPromise,
                          transferJobsPromise: info.transferJobsPromise,
                        },
                  );
                }
              }}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'sort'
        ? html`
            <${SortSheet}
              sortPref=${filesState.sortPref}
              kindFilter=${filesState.kindFilter || ''}
              onChange=${filesActions.setSortPref}
              onChangeKind=${filesActions.setKindFilter}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'item'
        ? (() => {
            const itemFav = favourites.find(
              (f) => f.machine === sheet.machine && f.path === sheet.entry?.path,
            );
            return html`
              <${ItemSheet}
                machine=${sheet.machine}
                entry=${sheet.entry}
                caps=${machineCapsFor(sheet.machine)}
                deviceNoun=${deviceNoun}
                technical=${technical}
                isStarred=${Boolean(itemFav)}
                isPinned=${Boolean(itemFav?.pinned)}
                showWhere=${!sheet.canSelect}
                onStartSelect=${sheet.canSelect ? (p) => filesActions.startSelect(p) : null}
                onSendTo=${(items) =>
                  filesActions.openSheet({ kind: 'send', sourceMachine: sheet.machine, items })}
                onDownload=${(item) => startDownload(sheet.machine, [item])}
                onReveal=${machineCapsFor(sheet.machine).hasReveal && link?.isLocalMachine?.(sheet.machine) === true
                  ? (item) => revealLocalEntry(sheet.machine, item)
                  : null}
                onToggleStar=${(item) => toggleStar(sheet.machine, item)}
                onTogglePin=${(item) => togglePin(sheet.machine, item)}
                onRename=${(item) =>
                  filesActions.openSheet({ kind: 'rename', machine: sheet.machine, entry: item })}
                onDelete=${(items) => requestDelete(sheet.machine, items, neighbourOf(items))}
                onClose=${filesActions.closeSheet}
              />
            `;
          })()
        : null}

      ${sheet?.kind === 'more'
        ? html`
            <${FolderMoreSheet}
              machine=${sheet.machine || activeFolderMachine}
              path=${sheet.path || resolvedFolderPath}
              caps=${machineCapsFor(sheet.machine || activeFolderMachine)}
              deviceNoun=${deviceNoun}
              showHidden=${filesState.showHidden}
              isStarred=${Boolean(currentFolderFav)}
              isPinned=${Boolean(currentFolderFav?.pinned)}
              sortPref=${filesState.sortPref}
              kindFilter=${filesState.kindFilter || ''}
              onOpenSort=${() => filesActions.openSheet({ kind: 'sort' })}
              onGoTo=${() => filesActions.openSheet({ ...sheet, kind: 'goTo' })}
              onNewFolder=${() =>
                filesActions.openSheet({
                  kind: 'mkdir',
                  machine: sheet.machine || activeFolderMachine,
                  parentPath: sheet.path || resolvedFolderPath,
                })}
              onUpload=${() => startUpload(sheet.machine || activeFolderMachine, sheet.path || resolvedFolderPath)}
              onToggleStarFolder=${() =>
                toggleStar(sheet.machine || activeFolderMachine, {
                  path: sheet.path || resolvedFolderPath,
                  name: folderDisplayName(sheet.path || resolvedFolderPath),
                  kind: 'dir',
                })}
              onTogglePinFolder=${() =>
                togglePin(sheet.machine || activeFolderMachine, {
                  path: sheet.path || resolvedFolderPath,
                  name: folderDisplayName(sheet.path || resolvedFolderPath),
                  kind: 'dir',
                })}
              onToggleHidden=${filesActions.setShowHidden}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'goTo'
        ? html`
            <${GoToFolderSheet}
              machine=${sheet.machine}
              path=${sheet.path}
              onGo=${(target) => {
                const href = routeHref({ section: 'files', view: 'folder', machine: sheet.machine, path: target });
                if (href === window.location.hash) filesActions.closeSheet();
                else navigateHref(href);
              }}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'mkdir'
        ? html`
            <${NewFolderSheet}
              machine=${sheet.machine}
              parentPath=${sheet.parentPath}
              link=${link}
              capsStore=${capsStore}
              folderChanges=${folderChanges}
              onCreated=${() => {
                if (!folderChanges) setReloadToken((n) => n + 1);
                if (onToast) onToast('Folder created.');
              }}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'rename'
        ? html`
            <${RenameSheet}
              machine=${sheet.machine}
              entry=${sheet.entry}
              link=${link}
              capsStore=${capsStore}
              folderChanges=${folderChanges}
              onRenamed=${(nextPath) => {
                const storage = safeStorage();
                applyPathChange(sheet.machine, sheet.entry.path, nextPath, sheet.entry.kind || 'file', {
                  storage,
                  localNode,
                  isLocalMachine: link?.isLocalMachine,
                  musicController,
                  // Where the person is by now.
                  route: routeRef.current,
                  replaceHref: (href) => {
                    window.history.replaceState(window.history.state, '', href);
                    window.dispatchEvent(new HashChangeEvent('hashchange'));
                  },
                });
                searchPathChangedRef.current?.(sheet.machine, sheet.entry.path, nextPath, sheet.entry.kind === 'dir');
                setRecentFiles(readRecentFiles(storage));
                returnTokenRef.current += 1;
                setReturnTarget({
                  machine: sheet.machine,
                  path: nextPath,
                  onlyIfOffscreen: true,
                  focus: true,
                  token: returnTokenRef.current,
                });
                if (!folderChanges) setReloadToken((n) => n + 1);
                loadFavourites({ forcePeers: true });
                if (onToast) onToast('Renamed.');
              }}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'filters'
        ? html`
            <${SearchFiltersSheet}
              size=${route.query?.size || ''}
              changed=${route.query?.changed || ''}
              onApply=${(picked) => changeSearch(route, picked)}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'sync-conflicts'
        ? html`
            <${SyncConflictsSheet}
              syncFolder=${sheet.syncFolder}
              localNode=${localNode}
              link=${link}
              folderChanges=${folderChanges}
              onChanged=${sheet.onChanged}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'sync-bin'
        ? html`
            <${SyncBinSheet}
              syncFolder=${sheet.syncFolder}
              localNode=${localNode}
              link=${link}
              folderChanges=${folderChanges}
              onChanged=${sheet.onChanged}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'missing'
        ? html`
            <${MissingItemSheet}
              title=${sheet.title}
              subtitle=${sheet.subtitle}
              showFindIt=${sheet.showFindIt}
              removeLabel=${sheet.removeLabel}
              onFindIt=${sheet.onFindIt}
              onRemove=${sheet.onRemove}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}

      ${sheet?.kind === 'sync-add'
        ? html`
            <${SyncAddMachineSheet}
              syncFolder=${sheet.syncFolder}
              localNode=${localNode}
              machines=${machines}
              link=${link}
              onChanged=${sheet.onChanged}
              onClose=${filesActions.closeSheet}
            />
          `
        : null}
    </div>
  `;
}

// ── Files Dock (bottom thumb-reach search, folder tools, selection bar, search chips) ────────

function SelectionActions({ machine, caps, sum, filesActions }) {
  const disabled = sum.count === 0 || !machine;
  return html`
    <div class="bar4">
      ${caps?.hasTransfer || caps?.hasDownload
        ? html`
            <button
              type="button"
              disabled=${disabled}
              onClick=${() => filesActions.bulkSend(machine, sum.items)}
            >
              <${Icon} name="send" />Send to
            </button>
          `
        : null}
      ${caps?.hasDownload
        ? html`
            <button
              type="button"
              disabled=${disabled || sum.fileCount === 0}
              onClick=${() => filesActions.bulkDownload(machine, sum.items)}
            >
              <${Icon} name="download" />Download
            </button>
          `
        : null}
      ${caps?.hasFavWrite
        ? html`
            <button
              type="button"
              disabled=${disabled}
              onClick=${() => filesActions.bulkStar(machine, sum.items)}
            >
              <${Icon} name="star" />Star
            </button>
          `
        : null}
      ${caps?.hasRemove
        ? html`
            <button
              type="button"
              class="danger"
              disabled=${disabled}
              onClick=${() => filesActions.bulkDelete(machine, sum.items)}
            >
              <${Icon} name="bin" />Delete
            </button>
          `
        : null}
    </div>
  `;
}

export function FilesDock({ route, filesState, filesActions, onNavigateHref }) {
  const { caps, selecting, selectedPaths, entries, resolvedPath, resolvedViewMode } = filesState;
  if (selecting) {
    const sum = selectionSummary(entries, selectedPaths);
    const machine = route.machine || filesState.machine;
    return html`
      <div class="dock">
        <${SelectionActions} machine=${machine} caps=${caps} sum=${sum} filesActions=${filesActions} />
      </div>
    `;
  }

  if (route.view === 'home') {
    return html`<div class="dock"><${SearchField} route=${route} onNavigate=${onNavigateHref} /></div>`;
  }

  if (route.view === 'folder') {
    const path = resolvedPath || route.path;
    return html`
      <div class="dock tools">
        <${SearchField}
          route=${route}
          machine=${route.machine}
          path=${path}
          name=${folderDisplayName(path)}
          label="Search"
          onNavigate=${onNavigateHref}
        />
        <button
          type="button"
          class="btn icon"
          aria-label=${resolvedViewMode === 'grid' ? 'Show as list' : 'Show as grid'}
          onClick=${() => {
            const next = resolvedViewMode === 'grid' ? 'list' : 'grid';
            writeFolderViewMode(safeStorage(), route.machine, path, next);
            filesActions.setViewModeOverride(next);
          }}
        >
          <${Icon} name=${resolvedViewMode === 'grid' ? 'list' : 'grid'} />
        </button>
        <button
          type="button"
          class="btn icon"
          aria-label="More"
          onClick=${() =>
            filesActions.openSheet({ kind: 'more', machine: route.machine, path })}
        >
          <${Icon} name="more" />
        </button>
      </div>
    `;
  }

  if (route.view === 'search') {
    return html`
      <div class="dock">
        <${SearchChips} route=${route} caps=${caps} onMore=${() => filesActions.openSheet({ kind: 'filters' })} />
        <${SearchField}
          route=${route}
          machine=${route.machine || null}
          name=${folderDisplayName(route.path)}
          onNavigate=${onNavigateHref}
        />
      </div>
    `;
  }

  return null;
}
