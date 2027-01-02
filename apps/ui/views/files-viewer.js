// Full-screen file viewer: pictures (pinch/double-tap zoom, pan, swipe neighbours, swipe down),
// machine-made previews for formats the WebView can't decode, video & audio via platform players
// on content addresses, text (128 KiB + load more), extensionless text probing, and in-place
// "Open in another app" staging with progress, cancel, and honest errors.
//
// One header carries everything: where you are, the actions, and the menu. The actions show in
// exactly one place: on the bar for a picture or text, on the card for a file that cannot be
// shown, and in the menu for whatever neither of them carries.

import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import {
  isNoHandler,
  isSealRefusal,
  keepLocalMark,
  plainErrorMessage,
  sealRefusalFileCard,
} from '../lib/errors.js';
import {
  baseFileName,
  canOpenExternally,
  entryCategory,
  entryIconName,
  extensionFromName,
  extractThumbMap,
  formatPathForDisplay,
  isExtensionlessName,
  mimeFromName,
  parentFilePath,
  plainCategoryLabel,
  revealLabel,
  viewerModeFromName,
} from '../lib/files.js';
import { buildFindItHref, isFileNotFoundError } from '../lib/path-change.js';
import { TEXT_CHUNK_BYTES, textPage } from '../lib/text-reader.js';
import { followTransfers } from '../lib/transfers.js';
import { isSilence } from '../lib/fleet.js';
import { afterSheets } from '../lib/history.js';
import { formatBytePair, formatBytes, formatRelativeTime } from '../lib/format.js';
import { createFullscreenController, formatSpeed, PLAYBACK_SPEEDS, queueNeighbors } from '../lib/player.js';
import { Choices, CutOff, Meter, Sheet, useAskAgain, useCutOff, writeClipboard } from './common.js';
import { FileNameSingle } from './file-name.js';
import { sayLate } from './kept.js';
import { MusicPlayer, VideoPlayer } from './player.js';
import { TextReader } from './text-reader.js';

const MEDIA_RECOVERY_WINDOW_MS = 10_000;
const HTTP_RESTART_RETRY_DELAYS_MS = [250, 500, 1000];
const PREVIEW_THUMB_SIZE = 512;
const MAX_ZOOM = 6;
const DOUBLE_TAP_ZOOM = 2.4;

function waitAbortable(ms, signal) {
  if (signal?.aborted) {
    return Promise.reject({ code: 'cancelled', message: 'The request was cancelled.' });
  }
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => {
      if (signal) signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    function onAbort() {
      window.clearTimeout(timer);
      reject({ code: 'cancelled', message: 'The request was cancelled.' });
    }
    if (signal) signal.addEventListener('abort', onAbort, { once: true });
  });
}

function isLocalMediaUrl(url) {
  return typeof url === 'string' && (url.startsWith('data:') || url.startsWith('blob:'));
}

function browserDecodesHeic() {
  if (typeof navigator === 'undefined') return false;
  const ua = String(navigator.userAgent || '');
  const isAppleWebKit =
    (/iPad|iPhone|iPod|Macintosh/i.test(ua) &&
      /AppleWebKit/i.test(ua) &&
      !/Chrome|Chromium|Edg|Firefox|CriOS|FxiOS/i.test(ua)) ||
    (navigator.platform === 'MacIntel' && Number(navigator.maxTouchPoints || 0) > 1);
  return isAppleWebKit;
}

function contentTypeMatchesMedia(kind, contentType) {
  if (typeof contentType !== 'string' || !contentType.trim()) return false;
  const base = contentType.split(';')[0].trim().toLowerCase();
  if (kind === 'image') return base.startsWith('image/');
  if (kind === 'audio') return base.startsWith('audio/') || base === 'application/ogg';
  if (kind === 'video') return base.startsWith('video/') || base === 'application/ogg';
  return false;
}

function classifyMintError(err) {
  if (err?.details?.reason === 'too_large_for_inline' || err?.status === 413) {
    return {
      code: 'too_large',
      status: err?.status || 413,
      message: err?.message || '',
      hint: err?.hint || '',
      details: err?.details || null,
      machine: err?.machine || null,
    };
  }
  if (err?.code === 'unsupported' || err?.code === 'needs_newer_legion') {
    return {
      code: err.code,
      message: err.message || '',
      hint: err.hint || '',
      details: err.details || null,
      machine: err.machine || null,
    };
  }
  if (err?.code === 'denied') {
    return {
      code: 'denied',
      message: err.message || "You're not allowed to open this file.",
      hint: err.hint || '',
      details: err.details || null,
      machine: err.machine || null,
    };
  }
  if (err?.code === 'not_found') {
    return {
      code: 'not_found',
      message: err.message || '',
      hint: err.hint || '',
      details: err.details || null,
      machine: err.machine || null,
    };
  }
  return {
    code: err?.code === 'timeout' ? 'timeout' : 'unreachable',
    message: err?.message || '',
    hint: err?.hint || '',
    details: err?.details || null,
    machine: err?.machine || null,
  };
}

function safeStorage() {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function clamp(v, min, max) {
  return Math.max(min, Math.min(max, v));
}

function pointerDist(a, b) {
  const dx = a.x - b.x;
  const dy = a.y - b.y;
  return Math.hypot(dx, dy);
}

function makeIdleOpenState(key) {
  return {
    key,
    status: 'idle', // 'idle' | 'starting' | 'downloading' | 'paused' | 'error'
    transferId: null,
    bytesDone: 0,
    bytesTotal: 0,
    pausedReason: null,
    error: null,
  };
}

// The shortest time the button says it is busy, so an open that returns at once does not flicker.
const MIN_OPENING_LABEL_MS = 400;

function menuRow(label, onClick, className = 'row') {
  return html`
    <button type="button" class=${className} onClick=${onClick}>
      <span class="body"><span class="title">${label}</span></span>
    </button>
  `;
}

function CopyRow({ text, label }) {
  const [said, setSaid] = useState('');
  useEffect(() => {
    if (!said) return undefined;
    const timer = window.setTimeout(() => setSaid(''), 1400);
    return () => window.clearTimeout(timer);
  }, [said]);
  return menuRow(said || label, async () => setSaid((await writeClipboard(text)) ? 'Copied' : 'Could not copy'));
}

export function FilesViewer({
  machine,
  path,
  entry,
  siblings = [],
  moreSiblings = false,
  link,
  capsStore = null,
  caps,
  capsError = null,
  musicController = null,
  musicState = null,
  transitionFromRect = null,
  onConsumeTransitionRect = null,
  onRegisterPopState = null,
  deviceNoun = 'phone',
  technical = false,
  isStarred = false,
  isPinned = false,
  onClose,
  onNavigateSibling,
  onNavigateFolder = null,
  onNavigateHref = null,
  onFileNotFound = null,
  onToggleStar,
  onTogglePin,
  onSendTo,
  onOpenExternally,
  onRename,
  onDelete,
}) {
  const name = entry?.name || baseFileName(path);
  const effectiveEntry = entry || { name, path, kind: 'file' };
  const rawCategory = entryCategory(effectiveEntry);
  const ext = extensionFromName(name);
  const tableMode = viewerModeFromName(name);
  const mime = effectiveEntry.mime || mimeFromName(name);
  const fileKey = `${machine || ''}\0${path || ''}`;
  const hasContentUrl = Boolean(caps?.hasContentUrl);
  const allowExternalOpen = Boolean(caps?.hasOpenExternally && canOpenExternally(effectiveEntry));
  // A file on this computer (desktop app) opens where it is, is never downloaded, and can be
  // shown in its folder.
  const isLocalFile = link?.isLocalMachine?.(machine) === true;
  const canReveal = isLocalFile && Boolean(caps?.hasReveal);
  const [chromeHidden, setChromeHidden] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [textToolsOpen, setTextToolsOpen] = useState(false);
  const [shownImage, setShownImage] = useState(null);
  const [pipActive, setPipActive] = useState(false);
  const [videoZoomAction, setVideoZoomAction] = useState(null);
  const [fullscreenState, setFullscreenState] = useState({
    active: false,
    source: null,
    pushedHistory: false,
    inFlight: false,
  });
  const [retryNonce, setRetryNonce] = useState(0);
  const [binaryTsVideo, setBinaryTsVideo] = useState(() => ({ key: fileKey, active: false }));
  const [mediaState, setMediaState] = useState(() => ({
    key: fileKey,
    url: null,
    loading: false,
    error: null,
    isFreshAddress: false,
    isMachinePreview: false,
  }));
  const [textState, setTextState] = useState({ key: fileKey });
  const [hashInfo, setHashInfo] = useState(() => ({ key: fileKey, value: null }));
  const [openState, setOpenState] = useState(() => makeIdleOpenState(fileKey));
  const [viewerNotice, setViewerNotice] = useState(null);
  const [notFoundProbe, setNotFoundProbe] = useState(() => ({
    key: fileKey,
    parentExists: false,
    nearestParent: null,
  }));

  const isBinaryTs = binaryTsVideo.key === fileKey && binaryTsVideo.active;
  const isExtensionlessProbe = rawCategory === 'other' && isExtensionlessName(name) && Boolean(caps?.hasRead);
  const category = isBinaryTs ? 'video' : rawCategory;
  const skipMediaPlayer =
    !isBinaryTs && (category === 'video' || category === 'audio') && tableMode === 'fallback';
  const managedAudio = Boolean(category === 'audio' && !skipMediaPlayer && musicController);
  const preferThumbPreview =
    category === 'image' &&
    tableMode === 'thumb_or_fallback' &&
    !((ext === 'heic' || ext === 'heif') && browserDecodesHeic());

  // Key media, text, hash, and external-open state synchronously to the active file so switching
  // a mounted viewer never flashes a previous file's address, progress, or error for even one frame.
  const activeMedia =
    mediaState.key === fileKey
      ? mediaState
      : {
          key: fileKey,
          url: null,
          loading: false,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        };
  const mediaUrl = activeMedia.url;
  const mediaLoading = activeMedia.loading;
  const activeMusicMatches = Boolean(
    managedAudio && musicState?.loaded && musicState.machine === machine && musicState.path === path,
  );
  const mediaError = managedAudio ? (activeMusicMatches ? musicState.mediaError : null) : activeMedia.error;

  const activeText = textState.key === fileKey ? textState : {};
  // Why the file did not come stays said while it is asked for again.
  const unreadRef = useRef(null);
  const isUnknown = caps?.known === false;
  const isTextLoading = (category === 'text' || isExtensionlessProbe) && !activeText.first && !activeText.binary;
  const failure = mediaError || activeText.error || (isUnknown ? capsError : null);
  let unread = null;
  if (failure) unread = isSilence(failure) && !(managedAudio && mediaError) ? failure : null;
  else if (unreadRef.current?.key === fileKey && (isUnknown || mediaLoading || isTextLoading)) {
    unread = unreadRef.current.error;
  } else unreadRef.current = null;
  useAskAgain(unread, () => {
    unreadRef.current = { key: fileKey, error: unread };
    askAnew();
  });
  const cutOff = useCutOff();
  const isViewerNotFound = isFileNotFoundError(mediaError) || isFileNotFoundError(activeText.error);

  useEffect(() => {
    if (!isViewerNotFound || !machine || !path) return undefined;
    if (typeof onFileNotFound === 'function') {
      onFileNotFound(machine, path);
    }
    let cancelled = false;
    const directParent = parentFilePath(path);
    const statCall = (targetPath) =>
      capsStore
        ? capsStore.call('fs.stat', { path: targetPath }, { on: machine }).then((r) => r.value)
        : link.call('fs.stat', { path: targetPath }, { on: machine });

    (async () => {
      let cur = directParent;
      let parentExists = false;
      let nearestParent = null;
      for (let step = 0; step < 6 && cur; step += 1) {
        try {
          const st = await statCall(cur);
          if (cancelled) return;
          if (st) {
            if (step === 0) parentExists = true;
            nearestParent = cur;
            break;
          }
        } catch {
          if (cancelled) return;
        }
        const nextParent = parentFilePath(cur);
        if (!nextParent || nextParent === cur) break;
        cur = nextParent;
      }
      if (!cancelled) {
        setNotFoundProbe({ key: fileKey, parentExists, nearestParent });
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [isViewerNotFound, machine, path, fileKey, capsStore, link, onFileNotFound]);
  const activeHash = hashInfo.key === fileKey ? hashInfo.value : null;
  const activeOpen = openState.key === fileKey ? openState : makeIdleOpenState(fileKey);

  const viewerRef = useRef(null);
  const imgRef = useRef(null);
  const videoRef = useRef(null);
  const audioRef = useRef(null);
  const musicAutoPlayRef = useRef(null);
  const fullscreenController = useMemo(
    () =>
      createFullscreenController({
        link,
        getElement: () => viewerRef.current,
        getVideo: () => videoRef.current,
        onChange: (next) => setFullscreenState(next),
      }),
    [link],
  );
  if (typeof window !== 'undefined' && window.location.hash) {
    fullscreenController.noteViewerHash(window.location.hash);
  }
  const abortRef = useRef(null);
  const noticeTimerRef = useRef(null);
  const activeFileKeyRef = useRef(fileKey);
  activeFileKeyRef.current = fileKey;
  const activeMediaUrlRef = useRef(mediaUrl);
  activeMediaUrlRef.current = mediaUrl;
  const mintedUrlRef = useRef(null);
  const mediaStateRef = useRef(activeMedia);
  mediaStateRef.current = activeMedia;
  const openStateRef = useRef(activeOpen);
  openStateRef.current = activeOpen;
  // The file key of an in-place open still waiting for the other app, so a second press made
  // before the button says it is busy is ignored too.
  const openingInPlaceKeyRef = useRef(null);
  // The file whose download has not been answered yet, so a second press does not fetch it twice.
  const downloadingKeyRef = useRef(null);
  // The open that was asked for last, so Cancel reaches one that has no transfer yet.
  const openAskRef = useRef(null);
  const followingRef = useRef(null);
  const playbackRef = useRef({ key: fileKey, time: 0, wantPlay: false });
  const pendingResumeRef = useRef(null);
  const recoveryRef = useRef({ key: fileKey, lastAttemptAt: 0, inFlight: false });
  const windowHiddenPauseRef = useRef(null);
  const endedRevokedRef = useRef(null);
  const prevHasContentRef = useRef(hasContentUrl);

  // Gesture state for picture zoom/pan/swipe.
  const gestureRef = useRef({
    scale: 1,
    tx: 0,
    ty: 0,
    pointers: new Map(),
    startX: 0,
    startY: 0,
    startTx: 0,
    startTy: 0,
    startTime: 0,
    moved: false,
    pinchStartDist: 0,
    pinchStartScale: 1,
    pinchMid: null,
    lastTapAt: 0,
    tapTimer: null,
  });

  const pictureSiblings = siblings.filter((s) => s && s.kind !== 'dir' && entryCategory(s) === 'image');
  const siblingIndex = pictureSiblings.findIndex((s) => s.path === path);

  function showViewerNotice(text, tone = 'neutral') {
    if (noticeTimerRef.current) {
      window.clearTimeout(noticeTimerRef.current);
      noticeTimerRef.current = null;
    }
    setViewerNotice({ key: activeFileKeyRef.current, text, tone });
    if (tone === 'neutral') {
      noticeTimerRef.current = window.setTimeout(() => {
        noticeTimerRef.current = null;
        setViewerNotice((prev) => (prev && prev.text === text ? null : prev));
      }, 2800);
    }
  }

  function revokeContentUrlNow(url) {
    if (!url || typeof link?.revokeContentUrl !== 'function') return Promise.resolve();
    if (mintedUrlRef.current === url) {
      mintedUrlRef.current = null;
    }
    try {
      const res = link.revokeContentUrl(url);
      if (res && typeof res.catch === 'function') {
        return res.catch(() => {});
      }
    } catch {
      // Best-effort ticket cleanup when closing or replacing a viewer address.
    }
    return Promise.resolve();
  }

  function revokeActiveMintedUrl() {
    const url = mintedUrlRef.current;
    if (url) {
      mintedUrlRef.current = null;
      return revokeContentUrlNow(url);
    }
    return Promise.resolve();
  }

  useEffect(() => {
    return () => {
      if (noticeTimerRef.current) {
        window.clearTimeout(noticeTimerRef.current);
        noticeTimerRef.current = null;
      }
      revokeActiveMintedUrl();
      // No file is open any more: an answer that comes now is late for every one of them.
      activeFileKeyRef.current = null;
    };
  }, []);

  /** Says what did not work, also over the next file, and outside the viewer once it is closed. */
  function sayFailed(what, err) {
    if (activeFileKeyRef.current === null) sayLate(what, err);
    else showViewerNotice(`${what} ${plainErrorMessage(err, '', { technical, deviceNoun })}`.trim(), 'error');
  }

  function applyImgTransform() {
    const el = imgRef.current;
    if (!el) return;
    const g = gestureRef.current;
    if (g.scale <= 1.01 && Math.abs(g.tx) < 0.5 && Math.abs(g.ty) < 0.5) {
      el.style.transform = '';
    } else {
      el.style.transform = `translate3d(${g.tx}px, ${g.ty}px, 0) scale(${g.scale})`;
    }
  }

  // Zooms so that the point under the fingers, the pointer or the double tap stays where it is,
  // and never lets an edge of the picture come further in than the edge of the screen.
  function zoomTo(scale, clientX, clientY) {
    const el = imgRef.current;
    const stage = el?.parentElement;
    if (!stage) return;
    const g = gestureRef.current;
    const next = clamp(scale, 1, MAX_ZOOM);
    const box = stage.getBoundingClientRect();
    const px = (clientX ?? box.left + box.width / 2) - (box.left + box.width / 2);
    const py = (clientY ?? box.top + box.height / 2) - (box.top + box.height / 2);
    const k = next / g.scale;
    g.tx = px - k * (px - g.tx);
    g.ty = py - k * (py - g.ty);
    g.scale = next;
    holdInside();
    applyImgTransform();
  }

  function holdInside() {
    const el = imgRef.current;
    const stage = el?.parentElement;
    const g = gestureRef.current;
    if (!stage || g.scale <= 1.02) {
      g.scale = 1;
      g.tx = 0;
      g.ty = 0;
      return;
    }
    const maxX = Math.max(0, (el.offsetWidth * g.scale - stage.clientWidth) / 2);
    const maxY = Math.max(0, (el.offsetHeight * g.scale - stage.clientHeight) / 2);
    g.tx = clamp(g.tx, -maxX, maxX);
    g.ty = clamp(g.ty, -maxY, maxY);
  }

  function resetZoom() {
    const g = gestureRef.current;
    g.scale = 1;
    g.tx = 0;
    g.ty = 0;
    applyImgTransform();
  }

  function stopMediaElements() {
    for (const ref of [videoRef, audioRef]) {
      const el = ref.current;
      if (el) {
        try {
          el.pause();
          el.removeAttribute('src');
          el.load();
        } catch {
          // Ignore media teardown errors.
        }
      }
    }
  }

  async function handleClose() {
    if (abortRef.current) {
      abortRef.current.abort();
      abortRef.current = null;
    }
    if (
      typeof document !== 'undefined' &&
      videoRef.current &&
      document.pictureInPictureElement === videoRef.current &&
      typeof document.exitPictureInPicture === 'function'
    ) {
      try {
        await document.exitPictureInPicture();
      } catch {
        // Ignore PiP exit errors on close.
      }
    }
    if (!managedAudio) {
      stopMediaElements();
      revokeActiveMintedUrl();
    }
    if (fullscreenController.getState().active) {
      await fullscreenController.leave();
    }
    link?.keepScreenOn?.(false);
    if (onClose) onClose();
  }

  const effectiveChromeHidden =
    category === 'image' &&
    chromeHidden &&
    activeOpen.status === 'idle' &&
    !(viewerNotice && viewerNotice.key === fileKey);

  // Register the single viewer-level fullscreen controller for history Back handling.
  useEffect(() => {
    if (typeof onRegisterPopState === 'function') {
      return onRegisterPopState(() => fullscreenController.handlePopState());
    }
    const onPopState = () => {
      fullscreenController.handlePopState();
    };
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, [fullscreenController, onRegisterPopState]);

  // Leaving full screen with its history entry takes the entries over it along, the menu's too.
  useEffect(() => {
    if (!fullscreenState.pushedHistory) setMoreOpen(false);
  }, [fullscreenState.pushedHistory]);

  // Picture viewer: hidden viewer bars and hidden system bars are one state owned by the controller.
  useEffect(() => {
    if (category === 'image' && effectiveChromeHidden) {
      fullscreenController.enter('picture', { orientation: 'none' });
    } else if (fullscreenController.getState().source === 'picture') {
      fullscreenController.leave();
    }
  }, [category, effectiveChromeHidden, fullscreenController]);

  // If the platform leaves immersive while a picture is hiding its bars, restore the viewer bars.
  useEffect(() => {
    let prevSource = null;
    if (fullscreenState.source === 'picture' && fullscreenState.active) {
      prevSource = 'picture';
    }
    return () => {
      if (prevSource === 'picture' && !fullscreenController.getState().active) {
        setChromeHidden(false);
      }
    };
  }, [fullscreenState.active, fullscreenState.source, fullscreenController]);

  useEffect(() => {
    return () => {
      fullscreenController.dispose();
      link?.keepScreenOn?.(false);
    };
  }, [fullscreenController, link]);

  // When a desktop window hides (e.g. closing while background transfers drain) or closes,
  // pause active media right where it is and leave full screen so reopening shows it paused.
  // If the loopback content listener tears down the stream while hidden, stay paused and
  // resumable and mint one fresh URL when the person presses play again.
  useEffect(() => {
    if (typeof link?.onWindowHidden !== 'function') return undefined;
    return link.onWindowHidden(() => {
      playbackRef.current.wantPlay = false;
      if (pendingResumeRef.current) {
        pendingResumeRef.current = { ...pendingResumeRef.current, play: false };
      }
      musicAutoPlayRef.current = null;
      let savedTime =
        playbackRef.current.key === activeFileKeyRef.current ? playbackRef.current.time : 0;
      for (const ref of [videoRef, audioRef]) {
        const el = ref.current;
        if (el) {
          if (typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && el.currentTime > 0) {
            savedTime = el.currentTime;
          }
          if (!el.paused) {
            try {
              el.pause();
            } catch {
              // Ignore pause errors on unready elements.
            }
          }
        }
      }
      if (activeMediaUrlRef.current && !isLocalMediaUrl(activeMediaUrlRef.current)) {
        windowHiddenPauseRef.current = {
          key: activeFileKeyRef.current,
          url: activeMediaUrlRef.current,
          time: savedTime,
          teardownDetected: false,
          refreshInFlight: false,
        };
      }
      if (fullscreenController.getState().active) {
        fullscreenController.leave();
      }
      fullscreenController.clearPlatformExitGuard?.();
      setChromeHidden(false);
      link?.keepScreenOn?.(false);
    });
  }, [link, fullscreenController]);

  // Modal focus isolation: mark background shell siblings outside `.viewer` inert while open,
  // keep Tab focus cycling strictly inside `.viewer` when no sheet scrim is on top, and return
  // focus to the element that opened the viewer once closed.
  useLayoutEffect(() => {
    const viewerEl = viewerRef.current;
    if (!viewerEl) return undefined;
    const openerEl =
      document.activeElement &&
      document.activeElement !== document.body &&
      document.activeElement !== document.documentElement &&
      typeof document.activeElement.focus === 'function' &&
      !viewerEl.contains(document.activeElement)
        ? document.activeElement
        : null;
    const saved = [];
    let node = viewerEl;
    while (node && node.parentElement) {
      const parent = node.parentElement;
      for (const sibling of Array.from(parent.children)) {
        if (sibling === node) continue;
        if (sibling.classList?.contains('scrim') || sibling.querySelector?.('.scrim')) continue;
        saved.push([sibling, Boolean(sibling.inert)]);
        sibling.inert = true;
      }
      if (parent.classList?.contains('app')) break;
      node = parent;
    }
    if (document.activeElement && !viewerEl.contains(document.activeElement)) {
      try {
        viewerEl.focus({ preventScroll: true });
      } catch {
        // Ignore focus failures.
      }
    }

    function onModalTab(e) {
      if (e.key !== 'Tab' || e.defaultPrevented) return;
      if (document.querySelector('.scrim')) return;
      const focusables = Array.from(
        viewerEl.querySelectorAll('button:not([disabled]), a[href], [role="slider"], [tabindex="0"]'),
      ).filter((el) => !el.closest('[inert]') && el.offsetParent !== null);
      if (focusables.length === 0) return;
      const active = document.activeElement;
      if (!viewerEl.contains(active) || active === viewerEl) {
        e.preventDefault();
        (e.shiftKey ? focusables[focusables.length - 1] : focusables[0]).focus();
      } else if (!e.shiftKey && active === focusables[focusables.length - 1]) {
        e.preventDefault();
        focusables[0].focus();
      } else if (e.shiftKey && active === focusables[0]) {
        e.preventDefault();
        focusables[focusables.length - 1].focus();
      }
    }

    window.addEventListener('keydown', onModalTab);
    return () => {
      window.removeEventListener('keydown', onModalTab);
      for (const [el, prev] of saved) {
        try {
          el.inert = prev;
        } catch {
          // Ignore detached nodes.
        }
      }
      if (openerEl && openerEl.isConnected && !openerEl.closest?.('[inert]')) {
        try {
          openerEl.focus({ preventScroll: true });
        } catch {
          // Ignore focus restoration errors.
        }
      }
    };
  }, []);

  function syncOpenStateFromTransfers(list) {
    const cur = openStateRef.current;
    if (cur.key !== fileKey) return;

    let match = null;
    if (cur.transferId) {
      match = list.find((t) => t && t.id === cur.transferId) || null;
    } else if (cur.status === 'idle') {
      match =
        list.find(
          (t) =>
            t &&
            t.openExternally &&
            t.direction === 'download' &&
            t.machine === machine &&
            t.path === path &&
            (t.state === 'queued' || t.state === 'running'),
        ) || null;
    }
    if (!match) return;

    const total = match.bytes_total || cur.bytesTotal || effectiveEntry.size || 0;
    const done = match.bytes_done || 0;

    if (match.state === 'queued' || match.state === 'running') {
      setOpenState({
        key: fileKey,
        status: 'downloading',
        transferId: match.id,
        bytesDone: done,
        bytesTotal: total,
        pausedReason: null,
        error: null,
      });
    } else if (match.state === 'paused') {
      setOpenState({
        key: fileKey,
        status: 'paused',
        transferId: match.id,
        bytesDone: done,
        bytesTotal: total,
        pausedReason: match.pausedReason || 'user',
        error: match.error || null,
      });
    } else if (match.state === 'failed') {
      const errObj =
        typeof match.error === 'string'
          ? { code: 'failed', message: match.error }
          : match.error || { code: 'failed', message: "Couldn't get this file ready." };
      setOpenState({
        key: fileKey,
        status: 'error',
        transferId: match.id,
        bytesDone: done,
        bytesTotal: total,
        pausedReason: null,
        error: errObj,
      });
    } else if (match.state === 'cancelling' || match.state === 'cancelled') {
      setOpenState(makeIdleOpenState(fileKey));
    } else if (match.state === 'done') {
      if (match.openError) {
        setOpenState({
          key: fileKey,
          status: 'error',
          transferId: match.id,
          bytesDone: total,
          bytesTotal: total,
          pausedReason: null,
          error: match.openError,
        });
      } else {
        setOpenState(makeIdleOpenState(fileKey));
      }
    }
  }

  // Subscribe to live device transfer updates while the viewer is mounted so in-place
  // "Open in another app" progress, pauses, cancellations, and post-download open errors update
  // immediately inside `.viewer`.
  useEffect(() => {
    setOpenState(makeIdleOpenState(fileKey));
    setViewerNotice(null);
    setTextToolsOpen(false);
    if (!allowExternalOpen) return undefined;

    followingRef.current = followTransfers(link, syncOpenStateFromTransfers);
    return followingRef.current.stop;
  }, [fileKey, allowExternalOpen, link]);

  async function handleOpenExternally() {
    if (!allowExternalOpen) return;
    const targetKey = fileKey;
    // A file on this computer opens in place: the button reads "Opening…" and no progress shows.
    const inPlace = isLocalFile;
    if (inPlace) {
      if (openingInPlaceKeyRef.current === targetKey) return;
      openingInPlaceKeyRef.current = targetKey;
    }
    const ask = { key: targetKey };
    openAskRef.current = ask;
    const startedAt = Date.now();
    const holdOpeningLabel = async () => {
      const wait = MIN_OPENING_LABEL_MS - (Date.now() - startedAt);
      if (inPlace && wait > 0) await new Promise((resolve) => window.setTimeout(resolve, wait));
    };
    setViewerNotice(null);
    setOpenState({
      key: targetKey,
      status: inPlace ? 'opening' : 'starting',
      transferId: null,
      bytesDone: 0,
      bytesTotal: effectiveEntry.size || 0,
      pausedReason: null,
      error: null,
    });

    try {
      const invokeOpen =
        typeof onOpenExternally === 'function'
          ? () => onOpenExternally(effectiveEntry)
          : typeof link?.openExternally === 'function'
            ? () =>
                link.openExternally({
                  machine,
                  path,
                  name,
                  size: effectiveEntry.size,
                  mime,
                })
            : null;
      if (!invokeOpen) {
        setOpenState({
          key: targetKey,
          status: 'error',
          transferId: null,
          bytesDone: 0,
          bytesTotal: effectiveEntry.size || 0,
          pausedReason: null,
          error: {
            code: 'unsupported',
            message: `Opening files in another app isn't available on this ${deviceNoun}.`,
          },
        });
        return;
      }

      const res = await invokeOpen();
      if (ask.cancelled) {
        if (res?.id) link.transferControl?.(res.id, 'cancel').catch(() => {});
        return;
      }
      await holdOpeningLabel();
      if (activeFileKeyRef.current !== targetKey) return;

      if (res?.openedImmediately) {
        setOpenState(makeIdleOpenState(targetKey));
        return;
      }

      if (res?.id) {
        setOpenState((prev) =>
          prev.key === targetKey
            ? {
                ...prev,
                status: prev.status === 'starting' ? 'downloading' : prev.status,
                transferId: res.id,
              }
            : prev,
        );
        followingRef.current?.read();
        return;
      }

      // Simple mock/caller that resolved without a queued transfer id.
      setOpenState(makeIdleOpenState(targetKey));
    } catch (err) {
      if (ask.cancelled || err?.code === 'cancelled') {
        setOpenState((prev) => (prev.key === targetKey && openAskRef.current === ask ? makeIdleOpenState(targetKey) : prev));
        return;
      }
      await holdOpeningLabel();
      if (activeFileKeyRef.current !== targetKey) {
        sayFailed(`${name} did not open in another app.`, err);
        return;
      }
      const errObj =
        err && typeof err === 'object' && typeof err.message === 'string'
          ? keepLocalMark(err, {
              code: err.code || 'failed',
              message: err.message,
              hint: err.hint || null,
              reason: err.reason || err.details?.reason || null,
              details: err.details || null,
            })
          : {
              code: 'failed',
              message: typeof err === 'string' ? err : "Couldn't open this file in another app.",
              hint: null,
              reason: null,
            };
      setOpenState({
        key: targetKey,
        status: 'error',
        transferId: null,
        bytesDone: 0,
        bytesTotal: effectiveEntry.size || 0,
        pausedReason: null,
        error: errObj,
      });
    } finally {
      if (inPlace && openingInPlaceKeyRef.current === targetKey) openingInPlaceKeyRef.current = null;
    }
  }

  async function handleCancelOpen() {
    const id = activeOpen.transferId;
    if (openAskRef.current?.key === fileKey) openAskRef.current.cancelled = true;
    setOpenState(makeIdleOpenState(fileKey));
    if (id && typeof link?.transferControl === 'function') {
      try {
        await link.transferControl(id, 'cancel');
      } catch {
        // Ignore cancel race if transfer already finished.
      }
    }
  }

  async function handleResumeOpen() {
    const id = activeOpen.transferId;
    if (!id || typeof link?.transferControl !== 'function') return;
    try {
      const updated = await link.transferControl(id, 'resume');
      if (activeFileKeyRef.current === fileKey && updated) {
        syncOpenStateFromTransfers([updated]);
      }
    } catch (err) {
      if (activeFileKeyRef.current === fileKey) {
        setOpenState((prev) => ({
          ...prev,
          status: 'error',
          error: keepLocalMark(err, {
            code: err?.code || 'failed',
            message: err?.message || "Couldn't resume getting this file ready.",
            hint: err?.hint || null,
            details: err?.details || null,
          }),
        }));
      }
    }
  }

  async function handleDownloadClick() {
    const targetKey = fileKey;
    if (!can.download || downloadingKeyRef.current === targetKey) return;
    downloadingKeyRef.current = targetKey;
    setOpenState((prev) => (prev.status === 'error' ? makeIdleOpenState(targetKey) : prev));
    showViewerNotice('Starting the download…', 'waiting');
    try {
      await link.download({ machine, path, name, size: effectiveEntry.size, mime: effectiveEntry.mime });
      if (activeFileKeyRef.current !== targetKey) return;
      // A browser keeps its own list of downloads; they are not in Activity.
      showViewerNotice(link.kind === 'http' ? 'Downloading.' : 'Downloading. See Activity.');
    } catch (err) {
      if (err?.code !== 'cancelled') sayFailed(`${name} was not downloaded.`, err);
      else if (activeFileKeyRef.current === targetKey) setViewerNotice(null);
    } finally {
      if (downloadingKeyRef.current === targetKey) downloadingKeyRef.current = null;
    }
  }

  async function handleReveal() {
    if (!canReveal || typeof link?.revealLocalFile !== 'function') return;
    try {
      await link.revealLocalFile({ machine, path });
    } catch (err) {
      sayFailed(`${name} could not be shown in its folder.`, err);
    }
  }

  async function fetchMachinePreview(targetKey, signal) {
    if (!caps?.hasThumb || (!capsStore && typeof link?.call !== 'function')) return false;
    try {
      const thumbArgs = { paths: [path], size: PREVIEW_THUMB_SIZE, fit: 'contain' };
      const res = capsStore
        ? (await capsStore.call('fs.thumb', thumbArgs, { on: machine, signal })).value
        : await link.call('fs.thumb', thumbArgs, { on: machine, signal });
      if (signal?.aborted || activeFileKeyRef.current !== targetKey) return true;
      const t = extractThumbMap(res)[path];
      if (t?.content && t?.mime) {
        setMediaState({
          key: targetKey,
          url: `data:${t.mime};base64,${t.content}`,
          loading: false,
          error: null,
          isFreshAddress: false,
          isMachinePreview: true,
        });
        return true;
      }
    } catch (err) {
      if (signal?.aborted || activeFileKeyRef.current !== targetKey) return true;
      if (isSilence(err)) {
        setMediaState({
          key: targetKey,
          url: null,
          loading: false,
          error: classifyMintError(err),
          isFreshAddress: false,
          isMachinePreview: false,
        });
        return true;
      }
    }
    return false;
  }

  // If content support flips from unsupported to supported while this viewer is sitting on an
  // unsupported fallback (for example after capabilities refresh), reload automatically.
  useEffect(() => {
    const prev = prevHasContentRef.current;
    prevHasContentRef.current = hasContentUrl;
    const errCode = mediaStateRef.current.error?.code;
    if (
      !prev &&
      hasContentUrl &&
      mediaStateRef.current.key === fileKey &&
      (errCode === 'unsupported' || errCode === 'needs_newer_legion')
    ) {
      setRetryNonce((n) => n + 1);
    }
  }, [hasContentUrl, fileKey]);

  // Delegate playable audio tracks to the single app-wide music controller so closing the
  // song's screen never stops playback and opening the same song resumes in place.
  const siblingsRef = useRef(siblings);
  siblingsRef.current = siblings;
  const entryRef = useRef(effectiveEntry);
  entryRef.current = effectiveEntry;
  // A song opened from a link plays before its folder is listed. Its neighbours join it then.
  const songCount = managedAudio ? siblings.filter((s) => s && entryCategory(s) === 'audio').length : 0;
  const capsRef = useRef(caps);
  capsRef.current = caps;
  useLayoutEffect(() => {
    if (!managedAudio || !musicController) return;
    musicController.openTrack({
      machine,
      path,
      entry: entryRef.current,
      siblings: siblingsRef.current,
      caps: capsRef.current,
    });
  }, [
    managedAudio,
    musicController,
    machine,
    path,
    songCount,
    caps?.known,
    caps?.hasContentUrl,
    caps?.hasTags,
    caps?.hasAudioThumb,
  ]);

  // Once capabilities have resolved for the active file, keep them latched across transient
  // `capsStore.invalidate()` refreshes (such as expanding Android Picture-in-Picture or returning
  // to the foreground) so a playing video or open viewer is never torn down and restarted at 0:00.
  const latchedCapsRef = useRef(null);
  if (latchedCapsRef.current?.key !== fileKey) {
    latchedCapsRef.current = null;
  }
  if (caps && caps.known !== false) {
    latchedCapsRef.current = {
      key: fileKey,
      known: true,
      hasContentUrl: Boolean(caps.hasContentUrl),
      hasThumb: Boolean(caps.hasThumb),
      hasRead: Boolean(caps.hasRead),
    };
  }
  const loadCaps =
    caps && caps.known === false && latchedCapsRef.current?.key === fileKey
      ? latchedCapsRef.current
      : caps;

  // Load media URL, machine preview, or text content whenever machine/path/mode changes.
  useEffect(() => {
    if (managedAudio) return undefined;
    if (abortRef.current) abortRef.current.abort();
    const ctrl = new AbortController();
    abortRef.current = ctrl;
    const targetKey = fileKey;

    resetZoom();
    playbackRef.current = { key: targetKey, time: 0, wantPlay: false };
    pendingResumeRef.current = null;
    recoveryRef.current = { key: targetKey, lastAttemptAt: 0, inFlight: false };
    windowHiddenPauseRef.current = null;
    endedRevokedRef.current = null;
    setPipActive(false);
    setMediaState({
      key: targetKey,
      url: null,
      loading: false,
      error: null,
      isFreshAddress: false,
      isMachinePreview: false,
    });
    setHashInfo({ key: targetKey, value: null });
    setTextState({ key: targetKey });

    const runCall = (tool, args, opts = {}) =>
      capsStore
        ? capsStore.call(tool, args, { ...opts, on: machine }).then((r) => r.value)
        : link.call(tool, args, { ...opts, on: machine });

    if (loadCaps && loadCaps.known === false) {
      if (category === 'image' || category === 'video' || category === 'audio') {
        setMediaState({
          key: targetKey,
          url: null,
          loading: true,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        });
      }
      return () => {
        ctrl.abort();
        stopMediaElements();
        revokeActiveMintedUrl();
      };
    }

    if (category === 'text' || isExtensionlessProbe) {
      runCall('fs.read', { path, offset: 0, length: TEXT_CHUNK_BYTES }, { signal: ctrl.signal })
        .then((res) => {
          if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) return;
          if (res?.encoding === 'base64') {
            if (ext === 'ts' && !isBinaryTs) {
              setBinaryTsVideo({ key: targetKey, active: true });
              return;
            }
            setTextState({ key: targetKey, binary: true });
          } else {
            setTextState({ key: targetKey, first: textPage(res, 0) });
          }
        })
        .catch((err) => {
          if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) return;
          setTextState(isExtensionlessProbe && !isSilence(err) ? { key: targetKey, binary: true } : { key: targetKey, error: err });
        });
    } else if (skipMediaPlayer) {
      // Known-unplayable formats (e.g. WMA, MIDI, AVI, WMV, FLV, RM) skip mounting a player
      // so we never waste bandwidth before showing the honest fallback card.
    } else if (preferThumbPreview) {
      if (caps?.hasThumb) {
        setMediaState({
          key: targetKey,
          url: null,
          loading: true,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        });
        fetchMachinePreview(targetKey, ctrl.signal).then((ok) => {
          if (!ok && !ctrl.signal.aborted && activeFileKeyRef.current === targetKey) {
            setMediaState({
              key: targetKey,
              url: null,
              loading: false,
              error: { code: 'decode', message: '' },
              isFreshAddress: false,
              isMachinePreview: false,
            });
          }
        });
      } else {
        setMediaState({
          key: targetKey,
          url: null,
          loading: false,
          error: { code: 'decode', message: '' },
          isFreshAddress: false,
          isMachinePreview: false,
        });
      }
    } else if (category === 'image' || category === 'video' || category === 'audio') {
      if (caps?.hasContentUrl && typeof link?.contentUrl === 'function') {
        setMediaState({
          key: targetKey,
          url: null,
          loading: true,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        });
        link
          .contentUrl({ machine, path, signal: ctrl.signal })
          .then((res) => {
            if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) {
              if (res?.url) revokeContentUrlNow(res.url);
              return;
            }
            if (!res?.url) {
              setMediaState({
                key: targetKey,
                url: null,
                loading: false,
                error: { code: 'unreachable', message: 'Preview is not available right now.' },
                isFreshAddress: false,
                isMachinePreview: false,
              });
              return;
            }
            revokeActiveMintedUrl();
            mintedUrlRef.current = res.url;
            setMediaState({
              key: targetKey,
              url: res.url,
              loading: false,
              error: null,
              isFreshAddress: false,
              isMachinePreview: false,
            });
          })
          .catch((err) => {
            if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) return;
            setMediaState({
              key: targetKey,
              url: null,
              loading: false,
              error: classifyMintError(err),
              isFreshAddress: false,
              isMachinePreview: false,
            });
          });
      } else if (category === 'image' && caps?.hasThumb) {
        setMediaState({
          key: targetKey,
          url: null,
          loading: true,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        });
        fetchMachinePreview(targetKey, ctrl.signal).then((ok) => {
          if (!ok && !ctrl.signal.aborted && activeFileKeyRef.current === targetKey) {
            setMediaState({
              key: targetKey,
              url: null,
              loading: false,
              error: { code: 'unsupported', message: 'Preview is not available.' },
              isFreshAddress: false,
              isMachinePreview: false,
            });
          }
        });
      } else if (
        category === 'image' &&
        caps?.hasRead &&
        effectiveEntry.size !== 0 &&
        !(effectiveEntry.size > 1048576)
      ) {
        // Inline fallback for small pictures on older machines without content addresses or thumbnails.
        setMediaState({
          key: targetKey,
          url: null,
          loading: true,
          error: null,
          isFreshAddress: false,
          isMachinePreview: false,
        });
        runCall('fs.read', { path, offset: 0, length: 1048576, encoding: 'base64' }, { signal: ctrl.signal })
          .then((res) => {
            if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) return;
            if (res?.eof && res?.content) {
              setMediaState({
                key: targetKey,
                url: `data:${mime};base64,${res.content}`,
                loading: false,
                error: null,
                isFreshAddress: false,
                isMachinePreview: false,
              });
            } else {
              setMediaState({
                key: targetKey,
                url: null,
                loading: false,
                error: { code: 'unsupported', message: 'Preview is not available on this machine yet.' },
                isFreshAddress: false,
                isMachinePreview: false,
              });
            }
          })
          .catch((err) => {
            if (ctrl.signal.aborted || activeFileKeyRef.current !== targetKey) return;
            setMediaState({
              key: targetKey,
              url: null,
              loading: false,
              error: err,
              isFreshAddress: false,
              isMachinePreview: false,
            });
          });
      } else {
        setMediaState({
          key: targetKey,
          url: null,
          loading: false,
          error: { code: 'unsupported', message: '' },
          isFreshAddress: false,
          isMachinePreview: false,
        });
      }
    }

    return () => {
      ctrl.abort();
      stopMediaElements();
      revokeActiveMintedUrl();
    };
  }, [
    managedAudio,
    machine,
    path,
    category,
    isExtensionlessProbe,
    skipMediaPlayer,
    preferThumbPreview,
    retryNonce,
    loadCaps?.known,
    loadCaps?.hasContentUrl,
    loadCaps?.hasThumb,
    loadCaps?.hasRead,
    capsStore,
  ]);

  const isAway = Boolean(unread || cutOff);
  const useVideoPlayer = category === 'video' && !skipMediaPlayer && !mediaError && !(isAway && !mediaUrl);
  const hasSong = activeMusicMatches && !musicState.mediaLoading;
  const useMusicPlayer = category === 'audio' && !skipMediaPlayer && !mediaError && !(isAway && isUnknown && !hasSong);
  const usingCustomPlayer = useVideoPlayer || useMusicPlayer;
  const isViewerFullscreen = Boolean(
    fullscreenState.active && (fullscreenState.source === 'button' || fullscreenState.source === 'rotation'),
  );
  const mediaQueue = useMemo(
    () => (category === 'video' || category === 'audio' ? queueNeighbors(siblings, path, category) : null),
    [siblings, path, category],
  );

  // Keyboard navigation inside viewer when the custom video/music player isn't mounted (pictures,
  // text, and unplayable/error screens): Escape exits full screen first then closes, F leaves
  // full screen, N/P step through video/audio queues so an unplayable file never strands the queue,
  // and Left/Right step through pictures.
  useLayoutEffect(() => {
    if (usingCustomPlayer) return undefined;
    function onKeyDown(e) {
      if (moreOpen || document.querySelector('.scrim')) return;
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const target = e.target;
      if (
        target &&
        typeof target === 'object' &&
        ((target.tagName === 'INPUT' && target.type !== 'range') ||
          target.tagName === 'TEXTAREA' ||
          target.tagName === 'SELECT' ||
          target.isContentEditable)
      ) {
        return;
      }
      if (e.key === 'Tab' && chromeHidden) {
        e.preventDefault();
        setChromeHidden(false);
        window.requestAnimationFrame(() => viewerRef.current?.querySelector('.viewer-top button')?.focus());
      } else if (category === 'image' && ['+', '=', '-', '0'].includes(e.key)) {
        e.preventDefault();
        const { scale } = gestureRef.current;
        zoomTo(e.key === '0' ? 1 : e.key === '-' ? scale / 1.4 : scale * 1.4);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        if (isViewerFullscreen) {
          fullscreenController.leave();
        } else if (!fullscreenController.recentlyExitedFromPlatform?.()) {
          handleClose();
        }
      } else if ((e.key === 'f' || e.key === 'F') && isViewerFullscreen) {
        e.preventDefault();
        fullscreenController.leave();
      } else if ((e.key === 'n' || e.key === 'N') && mediaQueue?.next && onNavigateSibling) {
        e.preventDefault();
        onNavigateSibling(mediaQueue.next);
      } else if ((e.key === 'p' || e.key === 'P') && mediaQueue?.prev && onNavigateSibling) {
        e.preventDefault();
        onNavigateSibling(mediaQueue.prev);
      } else if (category === 'image' && e.key === 'ArrowRight' && siblingIndex >= 0 && siblingIndex + 1 < pictureSiblings.length) {
        e.preventDefault();
        if (onNavigateSibling) onNavigateSibling(pictureSiblings[siblingIndex + 1]);
      } else if (category === 'image' && e.key === 'ArrowLeft' && siblingIndex > 0) {
        e.preventDefault();
        if (onNavigateSibling) onNavigateSibling(pictureSiblings[siblingIndex - 1]);
      }
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [
    usingCustomPlayer,
    moreOpen,
    chromeHidden,
    isViewerFullscreen,
    fullscreenController,
    mediaQueue,
    onNavigateSibling,
    category,
    siblingIndex,
    pictureSiblings.length,
  ]);

  // Load BLAKE3 hash when details sheet opens in technical mode.
  useEffect(() => {
    if (!moreOpen || !technical || !caps?.hasHash || activeHash) return;
    let alive = true;
    const targetKey = fileKey;
    const hashReq = capsStore
      ? capsStore.call('fs.hash', { path }, { on: machine }).then((r) => r.value)
      : link.call('fs.hash', { path }, { on: machine });
    hashReq
      .then((res) => {
        if (alive && res?.hash && activeFileKeyRef.current === targetKey) {
          setHashInfo({ key: targetKey, value: res.hash });
        }
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [moreOpen, technical, caps?.hasHash, capsStore, machine, path, fileKey, activeHash]);

  async function readMoreText(offset, length, signal) {
    const args = { path, offset, length };
    const opts = { on: machine, signal };
    return capsStore
      ? (await capsStore.call('fs.read', args, opts)).value
      : link.call('fs.read', args, opts);
  }

  function handleRetryMedia() {
    if (managedAudio && musicController) {
      musicController.retry();
      return;
    }
    unreadRef.current = null;
    askAnew();
  }

  function askAnew() {
    if (isUnknown) capsStore?.ensure(machine).catch(() => {});
    recoveryRef.current = { key: fileKey, lastAttemptAt: 0, inFlight: false };
    pendingResumeRef.current = null;
    setRetryNonce((n) => n + 1);
  }

  function noteMediaTime(expectedKey, el) {
    if (!el || activeFileKeyRef.current !== expectedKey) return;
    if (pendingResumeRef.current && pendingResumeRef.current.key === expectedKey) return;
    if (typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && !el.error) {
      if (playbackRef.current.key !== expectedKey) {
        playbackRef.current = { key: expectedKey, time: el.currentTime, wantPlay: !el.paused };
      } else {
        playbackRef.current.time = el.currentTime;
      }
    }
  }

  function noteMediaPlay(expectedKey, el) {
    if (!el || activeFileKeyRef.current !== expectedKey) return;
    if (category === 'video') {
      musicController?.pause?.();
    }
    if (playbackRef.current.key !== expectedKey) {
      playbackRef.current = { key: expectedKey, time: el.currentTime || 0, wantPlay: true };
    } else {
      playbackRef.current.wantPlay = true;
      if (!pendingResumeRef.current && Number.isFinite(el.currentTime) && el.currentTime > 0) {
        playbackRef.current.time = el.currentTime;
      }
    }
  }

  function noteMediaPause(expectedKey, el) {
    if (!el || activeFileKeyRef.current !== expectedKey) return;
    // Ignore pause events triggered as part of an error teardown or source swap.
    if (el.error || pendingResumeRef.current?.key === expectedKey) return;
    if (playbackRef.current.key === expectedKey) {
      playbackRef.current.wantPlay = false;
      if (!el.ended && Number.isFinite(el.currentTime)) {
        playbackRef.current.time = el.currentTime;
      }
    }
  }

  function applyPendingResume(expectedKey, expectedUrl, el) {
    const resume = pendingResumeRef.current;
    if (!resume || resume.key !== expectedKey || resume.url !== expectedUrl || !el) return false;
    pendingResumeRef.current = null;
    const duration = Number.isFinite(el.duration) && el.duration > 0 ? el.duration : null;
    const targetTime =
      resume.time > 0
        ? duration !== null
          ? Math.min(resume.time, Math.max(0, duration - 0.05))
          : resume.time
        : 0;
    playbackRef.current = { key: expectedKey, time: targetTime, wantPlay: Boolean(resume.play) };
    if (targetTime > 0 && Math.abs(el.currentTime - targetTime) > 0.05) {
      try {
        el.currentTime = targetTime;
      } catch {
        // Ignore seek failures on unseekable streams.
      }
    }
    if (resume.play) {
      const p = el.play();
      if (p && typeof p.catch === 'function') p.catch(() => {});
    }
    return true;
  }

  async function inspectFailedMediaUrl(kind, expectedUrl, el, signal) {
    const isMediaNetworkErr = kind !== 'image' && el?.error?.code === 2;

    if (typeof link?.contentStatus === 'function') {
      const st = await link.contentStatus(expectedUrl);
      if (signal?.aborted) return null;
      if (!st || typeof st !== 'object') {
        return { confirmedDecode: false, code: 'unreachable', retryable: true, message: '' };
      }
      if (st.status === 413 || st.error_code === 'too_large_for_inline') {
        return {
          confirmedDecode: false,
          code: 'too_large',
          retryable: false,
          status: st.status || 413,
          errorCode: st.error_code || null,
          message: st.error_message || '',
        };
      }
      if (st.status === 403) {
        return {
          confirmedDecode: false,
          code: 'denied',
          retryable: false,
          status: 403,
          errorCode: st.error_code || null,
          message: st.error_message || '',
        };
      }
      if (st.status === 404 || st.status === 410 || st.ticket_live === false) {
        return {
          confirmedDecode: false,
          code: 'not_found',
          retryable: true,
          status: st.status || null,
          errorCode: st.error_code || null,
          message: st.error_message || '',
        };
      }
      if (
        st.stream_failed ||
        st.request_count === 0 ||
        st.status === 429 ||
        (typeof st.status === 'number' && st.status >= 500)
      ) {
        return {
          confirmedDecode: false,
          code: 'unreachable',
          retryable: true,
          status: st.status || null,
          errorCode: st.stream_failed ? 'stream_failed' : st.error_code || null,
          message: st.error_message || '',
        };
      }
      if (
        (st.status === 200 || st.status === 206) &&
        !st.stream_failed &&
        contentTypeMatchesMedia(kind, st.content_type)
      ) {
        if (isMediaNetworkErr) {
          return { confirmedDecode: false, code: 'unreachable', retryable: true, errorCode: 'media_err_network', message: '' };
        }
        return { confirmedDecode: true, code: 'decode', retryable: false, message: '' };
      }
      return {
        confirmedDecode: false,
        code: 'unreachable',
        retryable: true,
        status: st.status || null,
        errorCode: st.error_code || null,
        message: st.error_message || '',
      };
    }

    if (isLocalMediaUrl(expectedUrl)) {
      return { confirmedDecode: true, code: 'decode', retryable: false, message: '' };
    }

    // Browser HTTP link: inspect the content URL with a HEAD request.
    try {
      const probe = await fetch(expectedUrl, { method: 'HEAD', signal });
      if (signal?.aborted) return null;
      if (probe.status === 413) {
        return { confirmedDecode: false, code: 'too_large', retryable: false, status: 413, message: '' };
      }
      if (probe.status === 403) {
        return { confirmedDecode: false, code: 'denied', retryable: false, status: 403, message: '' };
      }
      if (probe.status === 404 || probe.status === 410) {
        return { confirmedDecode: false, code: 'not_found', retryable: true, status: probe.status, message: '' };
      }
      if (probe.status === 429 || probe.status >= 500) {
        return { confirmedDecode: false, code: 'unreachable', retryable: true, status: probe.status, message: '' };
      }
      if (probe.ok && contentTypeMatchesMedia(kind, probe.headers.get('content-type'))) {
        if (isMediaNetworkErr) {
          return { confirmedDecode: false, code: 'unreachable', retryable: true, errorCode: 'media_err_network', message: '' };
        }
        return { confirmedDecode: true, code: 'decode', retryable: false, message: '' };
      }
      return { confirmedDecode: false, code: 'unreachable', retryable: true, status: probe.status, message: '' };
    } catch {
      if (signal?.aborted) return null;
      return { confirmedDecode: false, code: 'unreachable', retryable: true, errorCode: 'network_error', message: '' };
    }
  }

  function handlePipActiveChange(active) {
    const next = Boolean(active);
    setPipActive(next);
    if (next) {
      setMoreOpen(false);
    }
  }

  function mintFreshMediaUrlForResume(expectedKey, expectedUrl, { time = 0, play = true, clearRef = null } = {}) {
    const signal = abortRef.current?.signal;
    recoveryRef.current = { key: expectedKey, lastAttemptAt: Date.now(), inFlight: true };
    link
      .contentUrl({ machine, path, signal })
      .then((res) => {
        if (clearRef) clearRef();
        if (signal?.aborted || activeFileKeyRef.current !== expectedKey) {
          if (res?.url) revokeContentUrlNow(res.url);
          return;
        }
        recoveryRef.current.inFlight = false;
        if (!res?.url) {
          revokeContentUrlNow(expectedUrl);
          setMediaState({
            key: expectedKey,
            url: null,
            loading: false,
            error: { code: 'unreachable', message: '' },
            isFreshAddress: false,
            isMachinePreview: false,
          });
          return;
        }
        if (expectedUrl && expectedUrl !== res.url) {
          revokeContentUrlNow(expectedUrl);
        }
        mintedUrlRef.current = res.url;
        pendingResumeRef.current = {
          key: expectedKey,
          url: res.url,
          time,
          play,
        };
        setMediaState({
          key: expectedKey,
          url: res.url,
          loading: false,
          error: null,
          isFreshAddress: true,
          isMachinePreview: false,
        });
      })
      .catch((err) => {
        if (clearRef) clearRef();
        if (err?.code === 'cancelled' || signal?.aborted || activeFileKeyRef.current !== expectedKey) {
          return;
        }
        recoveryRef.current.inFlight = false;
        revokeContentUrlNow(expectedUrl);
        setMediaState({
          key: expectedKey,
          url: null,
          loading: false,
          error: classifyMintError(err),
          isFreshAddress: false,
          isMachinePreview: false,
        });
      });
  }

  function handleMediaEnded(expectedKey, expectedUrl) {
    if (activeFileKeyRef.current !== expectedKey) return;
    if (!expectedUrl || isLocalMediaUrl(expectedUrl)) return;
    endedRevokedRef.current = {
      key: expectedKey,
      url: expectedUrl,
      refreshInFlight: false,
    };
    revokeContentUrlNow(expectedUrl);
  }

  function handleMediaPipDismiss(expectedKey, expectedUrl, el) {
    if (activeFileKeyRef.current !== expectedKey) return Promise.resolve();
    playbackRef.current.wantPlay = false;
    if (pendingResumeRef.current) {
      pendingResumeRef.current = { ...pendingResumeRef.current, play: false };
    }
    const savedTime =
      el && typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && el.currentTime > 0
        ? el.currentTime
        : playbackRef.current.key === expectedKey
          ? playbackRef.current.time
          : 0;
    if (expectedUrl && !isLocalMediaUrl(expectedUrl)) {
      windowHiddenPauseRef.current = {
        key: expectedKey,
        url: expectedUrl,
        time: savedTime,
        teardownDetected: true,
        refreshInFlight: false,
      };
      return revokeContentUrlNow(expectedUrl);
    }
    return Promise.resolve();
  }

  function handleBeforeVideoSeek(expectedKey, expectedUrl, targetTime) {
    const canRefresh = Boolean(
      expectedUrl &&
        !isLocalMediaUrl(expectedUrl) &&
        caps?.hasContentUrl &&
        typeof link?.contentUrl === 'function',
    );
    if (!canRefresh) return false;

    const ended = endedRevokedRef.current;
    if (ended && ended.key === expectedKey && ended.url === expectedUrl) {
      if (ended.refreshInFlight) return true;
      ended.refreshInFlight = true;
      mintFreshMediaUrlForResume(expectedKey, expectedUrl, {
        time: Math.max(0, Number.isFinite(targetTime) ? targetTime : 0),
        play: false,
        clearRef: () => {
          if (endedRevokedRef.current === ended) endedRevokedRef.current = null;
        },
      });
      return true;
    }

    const hidden = windowHiddenPauseRef.current;
    if (hidden && hidden.key === expectedKey && hidden.url === expectedUrl && hidden.teardownDetected) {
      if (hidden.refreshInFlight) return true;
      hidden.refreshInFlight = true;
      mintFreshMediaUrlForResume(expectedKey, expectedUrl, {
        time: Math.max(0, Number.isFinite(targetTime) ? targetTime : 0),
        play: false,
        clearRef: () => {
          if (windowHiddenPauseRef.current === hidden) windowHiddenPauseRef.current = null;
        },
      });
      return true;
    }
    return false;
  }

  function handleBeforeResumePlay(kind, expectedKey, expectedUrl, el) {
    const ended = endedRevokedRef.current;
    if (ended && ended.key === expectedKey && ended.url === expectedUrl) {
      if (ended.refreshInFlight) return true;
      const canRefresh = Boolean(
        !isLocalMediaUrl(expectedUrl) &&
          caps?.hasContentUrl &&
          typeof link?.contentUrl === 'function',
      );
      if (!canRefresh) {
        endedRevokedRef.current = null;
        return false;
      }
      ended.refreshInFlight = true;
      mintFreshMediaUrlForResume(expectedKey, expectedUrl, {
        time: 0,
        play: true,
        clearRef: () => {
          if (endedRevokedRef.current === ended) endedRevokedRef.current = null;
        },
      });
      return true;
    }

    const hidden = windowHiddenPauseRef.current;
    if (!hidden || hidden.key !== expectedKey || hidden.url !== expectedUrl) {
      return false;
    }
    if (hidden.refreshInFlight) return true;

    const brokenAfterHide =
      hidden.teardownDetected || Boolean(el?.error) || el?.networkState === 3;
    const canRefresh = Boolean(
      !isLocalMediaUrl(expectedUrl) &&
        caps?.hasContentUrl &&
        typeof link?.contentUrl === 'function',
    );
    const savedTime = el?.ended
      ? 0
      : el && typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && el.currentTime > 0
        ? el.currentTime
        : hidden.time > 0
          ? hidden.time
          : playbackRef.current.key === expectedKey
            ? playbackRef.current.time
            : 0;
    if (!brokenAfterHide || !canRefresh) {
      windowHiddenPauseRef.current = null;
      playbackRef.current = { key: expectedKey, time: savedTime, wantPlay: true };
      return false;
    }

    hidden.refreshInFlight = true;
    mintFreshMediaUrlForResume(expectedKey, expectedUrl, {
      time: savedTime,
      play: true,
      clearRef: () => {
        if (windowHiddenPauseRef.current === hidden) {
          windowHiddenPauseRef.current = null;
        }
      },
    });
    return true;
  }

  function handleMediaElementError(kind, expectedKey, expectedUrl, el) {
    if (activeFileKeyRef.current !== expectedKey || activeMediaUrlRef.current !== expectedUrl) {
      return false;
    }

    const ended = endedRevokedRef.current;
    if (kind !== 'image' && ended && ended.key === expectedKey && ended.url === expectedUrl) {
      return true;
    }

    const hidden = windowHiddenPauseRef.current;
    if (
      kind !== 'image' &&
      hidden &&
      hidden.key === expectedKey &&
      hidden.url === expectedUrl
    ) {
      // Loopback stream aborted while paused for a hidden desktop window or dismissed PiP: keep
      // the element paused and resumable without retrying the dead URL until the person plays.
      hidden.teardownDetected = true;
      if (el && typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && el.currentTime > 0) {
        hidden.time = el.currentTime;
      }
      return true;
    }

    void handleMediaElementErrorAsync(kind, expectedKey, expectedUrl, el);
    return false;
  }

  async function handleMediaElementErrorAsync(kind, expectedKey, expectedUrl, el) {

    const now = Date.now();
    const rec = recoveryRef.current;
    const sameFile = rec.key === expectedKey;
    if (sameFile && rec.inFlight) return;
    const recentlyTried =
      sameFile && rec.lastAttemptAt > 0 && now - rec.lastAttemptAt < MEDIA_RECOVERY_WINDOW_MS;
    const canRefresh = Boolean(caps?.hasContentUrl && typeof link?.contentUrl === 'function');
    const signal = abortRef.current?.signal;

    const inspection = await inspectFailedMediaUrl(kind, expectedUrl, el, signal);
    if (!inspection || activeFileKeyRef.current !== expectedKey || activeMediaUrlRef.current !== expectedUrl) {
      return;
    }
    if (recoveryRef.current.key === expectedKey && recoveryRef.current.inFlight) {
      return;
    }

    // On a first failure outside the 10-second loop guard, silently request ONE fresh content
    // address for non-fatal responses (never retry 413/403 or local blob:/data: URLs) so
    // expired tickets, restarted doors, and evicted streams self-heal transparently.
    if (
      !isLocalMediaUrl(expectedUrl) &&
      inspection.code !== 'too_large' &&
      inspection.code !== 'denied' &&
      !recentlyTried &&
      canRefresh
    ) {
      const savedTime =
        el && typeof el.currentTime === 'number' && Number.isFinite(el.currentTime) && el.currentTime > 0
          ? el.currentTime
          : playbackRef.current.key === expectedKey
            ? playbackRef.current.time
            : 0;
      const savedPlay =
        kind !== 'image' &&
        Boolean(
          (playbackRef.current.key === expectedKey && playbackRef.current.wantPlay) ||
            (el && !el.paused && !el.ended),
        );

      recoveryRef.current = { key: expectedKey, lastAttemptAt: now, inFlight: true };
      try {
        let res = null;
        for (let attempt = 0; ; attempt += 1) {
          try {
            res = await link.contentUrl({ machine, path, signal });
            break;
          } catch (mintErr) {
            const isRestartingDoor =
              link?.kind === 'http' &&
              mintErr?.code === 'unreachable' &&
              mintErr?.status == null &&
              attempt < HTTP_RESTART_RETRY_DELAYS_MS.length;
            if (!isRestartingDoor || signal?.aborted || activeFileKeyRef.current !== expectedKey) {
              throw mintErr;
            }
            await waitAbortable(HTTP_RESTART_RETRY_DELAYS_MS[attempt], signal);
          }
        }
        if (signal?.aborted || activeFileKeyRef.current !== expectedKey) {
          if (res?.url) revokeContentUrlNow(res.url);
          return;
        }
        recoveryRef.current.inFlight = false;
        if (!res?.url) {
          revokeContentUrlNow(expectedUrl);
          setMediaState({
            key: expectedKey,
            url: null,
            loading: false,
            error: { code: 'unreachable', machine, message: '' },
            isFreshAddress: false,
            isMachinePreview: false,
          });
          return;
        }
        if (expectedUrl && expectedUrl !== res.url) {
          revokeContentUrlNow(expectedUrl);
        }
        mintedUrlRef.current = res.url;
        if (kind !== 'image') {
          pendingResumeRef.current = {
            key: expectedKey,
            url: res.url,
            time: savedTime,
            play: savedPlay,
          };
        }
        setMediaState({
          key: expectedKey,
          url: res.url,
          loading: false,
          error: null,
          isFreshAddress: true,
          isMachinePreview: false,
        });
      } catch (err) {
        if (err?.code === 'cancelled' || signal?.aborted || activeFileKeyRef.current !== expectedKey) {
          return;
        }
        recoveryRef.current.inFlight = false;
        revokeContentUrlNow(expectedUrl);
        setMediaState({
          key: expectedKey,
          url: null,
          loading: false,
          error: classifyMintError(err),
          isFreshAddress: false,
          isMachinePreview: false,
        });
      }
      return;
    }

    // Confirmed picture decode failure: try a machine-made thumbnail preview before giving up.
    if (
      inspection.confirmedDecode &&
      kind === 'image' &&
      caps?.hasThumb &&
      !mediaStateRef.current.isMachinePreview
    ) {
      const ok = await fetchMachinePreview(expectedKey, signal);
      if (ok) {
        revokeContentUrlNow(expectedUrl);
        return;
      }
      if (signal?.aborted || activeFileKeyRef.current !== expectedKey) return;
    }

    if (activeFileKeyRef.current !== expectedKey || activeMediaUrlRef.current !== expectedUrl) {
      return;
    }
    revokeContentUrlNow(expectedUrl);
    setMediaState({
      key: expectedKey,
      url: null,
      loading: false,
      error: {
        code: inspection.code,
        machine,
        message: inspection.message || '',
        status: inspection.status || null,
        errorCode: inspection.errorCode || null,
      },
      isFreshAddress: false,
      isMachinePreview: false,
    });
  }

  // Pointer handlers for picture stage: pinch zoom, double-tap zoom, pan, swipe neighbours, swipe down close, tap chrome.
  function onStagePointerDown(e) {
    if (category !== 'image' || e.button > 0) return;
    const g = gestureRef.current;
    g.pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (g.pointers.size === 1) {
      g.startX = e.clientX;
      g.startY = e.clientY;
      g.startTx = g.tx;
      g.startTy = g.ty;
      g.startTime = Date.now();
      g.moved = false;
    } else if (g.pointers.size === 2) {
      const pts = Array.from(g.pointers.values());
      g.pinchStartDist = Math.max(1, pointerDist(pts[0], pts[1]));
      g.pinchStartScale = g.scale;
      g.pinchMid = { x: (pts[0].x + pts[1].x) / 2, y: (pts[0].y + pts[1].y) / 2 };
      g.moved = true;
    }
  }

  function onStagePointerMove(e) {
    if (category !== 'image') return;
    const g = gestureRef.current;
    if (!g.pointers.has(e.pointerId)) return;
    g.pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (g.pointers.size === 2) {
      const pts = Array.from(g.pointers.values());
      const dist = pointerDist(pts[0], pts[1]);
      const mid = { x: (pts[0].x + pts[1].x) / 2, y: (pts[0].y + pts[1].y) / 2 };
      // Two fingers moving together drag the picture; moving apart zoom it.
      g.tx += mid.x - g.pinchMid.x;
      g.ty += mid.y - g.pinchMid.y;
      g.pinchMid = mid;
      g.moved = true;
      zoomTo(g.pinchStartScale * (dist / g.pinchStartDist), mid.x, mid.y);
      return;
    }

    if (g.pointers.size === 1) {
      const dx = e.clientX - g.startX;
      const dy = e.clientY - g.startY;
      if (Math.hypot(dx, dy) > 8) g.moved = true;
      if (g.scale > 1.02) {
        g.tx = g.startTx + dx;
        g.ty = g.startTy + dy;
        holdInside();
        applyImgTransform();
      } else if (g.moved && Math.abs(dy) > Math.abs(dx) && dy > 0) {
        g.ty = dy * 0.6;
        applyImgTransform();
      } else if (g.moved && Math.abs(dx) > Math.abs(dy)) {
        g.tx = dx * 0.45;
        applyImgTransform();
      }
    }
  }

  function onStagePointerUp(e) {
    if (category !== 'image') return;
    const g = gestureRef.current;
    const wasSingle = g.pointers.size === 1;
    g.pointers.delete(e.pointerId);
    if (!wasSingle) {
      const rest = g.pointers.values().next().value;
      if (rest) Object.assign(g, { startX: rest.x, startY: rest.y, startTx: g.tx, startTy: g.ty });
      return;
    }

    const dx = e.clientX - g.startX;
    const dy = e.clientY - g.startY;
    const dt = Math.max(1, Date.now() - g.startTime);

    if (!g.moved && dt < 300) {
      const now = Date.now();
      if (now - g.lastTapAt < 280) {
        // Double tap toggles zoom.
        g.lastTapAt = 0;
        if (g.tapTimer) {
          clearTimeout(g.tapTimer);
          g.tapTimer = null;
        }
        if (g.scale > 1.05) {
          resetZoom();
        } else {
          zoomTo(DOUBLE_TAP_ZOOM, e.clientX, e.clientY);
        }
      } else {
        g.lastTapAt = now;
        g.tapTimer = window.setTimeout(() => {
          g.tapTimer = null;
          setChromeHidden((v) => !v);
        }, 290);
      }
      return;
    }

    if (g.scale <= 1.02) {
      // Swipe down closes viewer.
      if (dy > 85 && dy > Math.abs(dx) * 1.4) {
        resetZoom();
        handleClose();
        return;
      }
      // Swipe sideways navigates to previous / next picture in folder order.
      if (Math.abs(dx) > 54 && Math.abs(dx) > Math.abs(dy) * 1.4) {
        resetZoom();
        if (dx < 0 && siblingIndex >= 0 && siblingIndex + 1 < pictureSiblings.length) {
          if (onNavigateSibling) onNavigateSibling(pictureSiblings[siblingIndex + 1]);
          return;
        }
        if (dx > 0 && siblingIndex > 0) {
          if (onNavigateSibling) onNavigateSibling(pictureSiblings[siblingIndex - 1]);
          return;
        }
      }
      resetZoom();
    }
  }

  // A trackpad pinch arrives as a wheel with Ctrl held. A plain wheel moves a zoomed picture.
  function onStageWheel(e) {
    if (category !== 'image' || !imgRef.current) return;
    const g = gestureRef.current;
    if (e.ctrlKey || e.metaKey) {
      e.preventDefault();
      zoomTo(g.scale * Math.exp(-clamp(e.deltaY, -60, 60) / 100), e.clientX, e.clientY);
    } else if (g.scale > 1.02) {
      e.preventDefault();
      g.tx -= e.deltaX;
      g.ty -= e.deltaY;
      holdInside();
      applyImgTransform();
    }
  }

  function onStagePointerCancel(e) {
    gestureRef.current.pointers.delete(e.pointerId);
    if (gestureRef.current.scale <= 1.02) resetZoom();
  }

  function openProgressLabel() {
    if (activeOpen.status === 'paused') {
      return activeOpen.pausedReason === 'wifi_only' ? 'Paused until Wi-Fi.' : 'Paused.';
    }
    if (activeOpen.bytesTotal > 0) {
      const done = activeOpen.bytesDone > 0;
      return `Getting it ready… ${
        done
          ? formatBytePair(activeOpen.bytesDone, activeOpen.bytesTotal)
          : `0 of ${formatBytes(activeOpen.bytesTotal)}`
      }`;
    }
    return 'Getting it ready…';
  }

  function openProgressPct() {
    if (activeOpen.bytesTotal > 0 && activeOpen.bytesDone > 0) {
      return Math.max(2, Math.min(100, Math.round((activeOpen.bytesDone / activeOpen.bytesTotal) * 100)));
    }
    return null;
  }

  function renderOpenTrack() {
    const pct = openProgressPct();
    return html`<${Meter} value=${pct ?? 0} level="" ease className=${pct == null ? 'viewer-track waiting' : 'viewer-track'} />`;
  }

  const here = { technical, deviceNoun };
  const facts = [
    plainCategoryLabel(effectiveEntry),
    effectiveEntry.size != null ? formatBytes(effectiveEntry.size) : null,
  ].filter(Boolean);

  // What this file allows here. The overlay opened from the small player has no folder behind it,
  // so it passes no handlers for some of these. A file that is gone can only be let go of.
  const isGone = isFileNotFoundError(mediaError) || isFileNotFoundError(activeText.error);
  const can = {
    open: allowExternalOpen && !isGone,
    download: Boolean(caps?.hasDownload) && !isGone,
    send: Boolean((caps?.hasTransfer || caps?.hasDownload) && onSendTo) && !isGone,
    star: Boolean(caps?.hasFavWrite && onToggleStar) && (!isGone || isStarred),
    pin: Boolean(caps?.hasFavWrite && onTogglePin) && (!isGone || isPinned),
    reveal: canReveal && !isGone,
    rename: Boolean(caps?.hasMove && onRename) && !isGone,
    remove: Boolean(caps?.hasRemove && onDelete) && !isGone,
  };
  const openingInPlace = activeOpen.status === 'opening';
  const staging = ['starting', 'downloading', 'paused'].includes(activeOpen.status);

  const ACTIONS = {
    open: {
      key: 'open',
      label: 'Open in another app',
      busy: openingInPlace,
      run: handleOpenExternally,
    },
    download: { key: 'download', label: 'Download', run: handleDownloadClick },
    reveal: { key: 'reveal', label: revealLabel(), run: handleReveal },
    retry: { key: 'retry', label: 'Try again', run: handleRetryMedia },
    resume: { key: 'resume', label: 'Resume now', run: handleResumeOpen },
    cancel: { key: 'cancel', label: 'Cancel', run: handleCancelOpen },
  };

  // Only the first two ways forward are buttons; the menu holds the rest.
  function waysToGetIt() {
    return ['open', 'download', 'reveal'].filter((key) => can[key]).slice(0, 2).map((key) => ACTIONS[key]);
  }

  // Previous and next of the same kind, for stepping past a file that cannot be shown.
  const steps =
    category === 'image'
      ? {
          prev: siblingIndex > 0 ? pictureSiblings[siblingIndex - 1] : null,
          next: siblingIndex >= 0 ? pictureSiblings[siblingIndex + 1] || null : null,
        }
      : { prev: mediaQueue?.prev || null, next: mediaQueue?.next || null };

  function stepButton(way, label, className) {
    const target = onNavigateSibling ? steps[way] : null;
    if (!target) return null;
    return html`
      <button
        type="button"
        class=${className}
        aria-label=${label}
        title=${label}
        onPointerDown=${(e) => e.stopPropagation()}
        onClick=${() => onNavigateSibling(target)}
      >
        <${Icon} name="back" />
      </button>
    `;
  }

  // Everything that is not the file itself: what it is, or why it cannot be shown, and what to do.
  let cardActions = null;
  function renderCard(said, { hint = '', actions = [], track = null, live = false } = {}) {
    cardActions = new Set(actions.map((a) => a.key));
    return html`
      <div class="said viewer-card">
        <div class="viewer-card-top">
          ${stepButton('prev', 'Previous', 'btn icon viewer-card-prev')}
          <span class="viewer-card-icon" aria-hidden="true"><${Icon} name=${entryIconName(effectiveEntry)} /></span>
          ${stepButton('next', 'Next', 'btn icon viewer-card-next')}
        </div>
        <strong class="name" role="heading" aria-level="2" aria-label=${name} title=${name}>
          <${FileNameSingle} name=${name} lines=${3} titleOnHover=${false} />
        </strong>
        <p role=${live ? 'status' : null}>${said}</p>
        ${hint ? html`<small>${hint}</small>` : null}
        ${track}
        ${actions.length
          ? html`
              <div class="viewer-card-actions">
                ${actions.map((a, i) => {
                  const cls = i === 0 && a.key !== 'cancel' ? 'btn primary' : 'btn';
                  return a.href
                    ? html`<a key=${a.key} class=${cls} href=${a.href} onClick=${a.run}>${a.label}</a>`
                    : html`
                        <button
                          key=${a.key}
                          type="button"
                          class=${cls}
                          aria-busy=${a.busy ? 'true' : null}
                          onClick=${a.run}
                        >
                          ${a.label}
                        </button>
                      `;
                })}
              </div>
            `
          : null}
      </div>
    `;
  }

  // Why opening in another app failed, in one sentence, with what is left to do about it.
  function describeOpenError() {
    const err = activeOpen.error || {};
    // A sealed-session refusal is `unsupported` too, but about the route, not this device's apps.
    const sealCard = isSealRefusal(err) ? sealRefusalFileCard(err, { machine, ...here }) : null;
    const noHandler = !sealCard && isNoHandler(err);
    // A file on this computer that is gone has no folder to show and nothing to try again.
    const goneHere = isLocalFile && err.code === 'not_found';
    const said = sealCard
      ? sealCard.body
      : noHandler
        ? `No app on this ${deviceNoun} can open this file.`
        : plainErrorMessage(err, "Couldn't open this file in another app.", here);
    const hint = technical
      ? [
          String(err.hint || '').replace(/\.$/, ''),
          err.code ? `code: ${err.code}` : '',
          err.reason ? `reason: ${err.reason}` : '',
          err.details?.detail || '',
        ]
          .filter(Boolean)
          .join(', ')
      : '';
    const actions = [
      allowExternalOpen && !noHandler && !goneHere && err.code !== 'denied'
        ? { ...ACTIONS.retry, run: handleOpenExternally }
        : null,
      can.download ? ACTIONS.download : null,
      can.reveal && !goneHere ? ACTIONS.reveal : null,
    ].filter(Boolean);
    return { said, hint, actions };
  }

  // A file that is not shown here. While it is being fetched for another app, or when that
  // failed, the same card says so.
  function renderFileCard(said, { hint = '', actions = waysToGetIt() } = {}) {
    if (staging) {
      return renderCard(openProgressLabel(), {
        track: renderOpenTrack(),
        live: true,
        actions: activeOpen.status === 'paused' ? [ACTIONS.resume, ACTIONS.cancel] : [ACTIONS.cancel],
      });
    }
    if (activeOpen.status === 'error') {
      const failed = describeOpenError();
      return renderCard(failed.said, { hint: failed.hint, live: true, actions: failed.actions.slice(0, 2) });
    }
    if (cutOff && (actions.length || isUnknown)) return html`<${CutOff} />`;
    return renderCard(said, { hint, actions });
  }

  function renderNotFoundCard() {
    const directParent = parentFilePath(path) || '~';
    const probe = notFoundProbe.key === fileKey ? notFoundProbe : { parentExists: false, nearestParent: null };
    const findHref = buildFindItHref(machine, path, { searchRoot: probe.nearestParent || '~' });
    const where = directParent !== '~' ? `in ${formatPathForDisplay(directParent, { technical })} on` : 'on';
    return renderCard(`No longer ${where} ${machine}.`, {
      actions: [
        {
          key: 'find',
          label: 'Find it',
          href: findHref,
          run: (e) => {
            e.preventDefault();
            if (typeof onNavigateHref === 'function') {
              onNavigateHref(findHref);
            } else {
              window.location.hash = findHref;
            }
          },
        },
        probe.parentExists && directParent
          ? {
              key: 'folder',
              label: 'Open folder',
              run: () => {
                if (typeof onNavigateFolder === 'function') {
                  onNavigateFolder(machine, directParent);
                } else if (typeof onClose === 'function') {
                  onClose();
                }
              },
            }
          : null,
      ].filter(Boolean),
    });
  }

  function technicalErrorDetail(err) {
    if (!technical || !err) return '';
    return [
      err.status ? `HTTP ${err.status}` : '',
      err.errorCode || err.details?.reason || (err.code && err.code !== 'decode' ? err.code : ''),
      err.hint || '',
    ]
      .filter(Boolean)
      .join(', ');
  }

  // One sentence for why this file is not on screen, and the way forward that fits it.
  function renderErrorCard(err) {
    const hint = technicalErrorDetail(err);
    const words = (fallback) => plainErrorMessage(err.machine ? err : { ...err, machine }, fallback, here);
    const again = { hint, actions: [ACTIONS.retry] };
    const verb = category === 'image' ? 'show' : category === 'text' ? 'show' : 'play';
    const thing =
      category === 'image' ? 'picture' : category === 'video' ? 'video' : category === 'audio' ? 'audio' : 'file';

    if (err.details?.reason === 'relay_too_old') {
      // The error's own words say which machine needs the update; any machine on the path can
      // send this, so the card names nobody on its say-so.
      return renderFileCard(words('A machine in between needs an update before it can pass this file along.'), again);
    }
    if (err.details?.reason === 'unknown_machine') {
      return renderFileCard(words(`This device doesn't know a machine called ${err.details?.target || machine}.`), {
        hint,
        actions: [],
      });
    }
    if (isFileNotFoundError(err)) return renderNotFoundCard();
    if (err.code === 'too_large') return renderFileCard('Too large to show here.', { hint });
    if (err.code === 'denied') {
      return renderFileCard(words("You're not allowed to open this file."), { hint, actions: [] });
    }
    const sealCard = sealRefusalFileCard(err, { machine, ...here });
    if (sealCard) return renderFileCard(sealCard.body, again);
    if (err.code === 'unsupported' || err.code === 'needs_newer_legion') {
      return renderFileCard(
        `Legion on ${machine} needs an update to ${verb} ${thing === 'picture' ? 'pictures' : thing} here.`,
        { hint },
      );
    }
    if (err.code === 'decode') {
      return renderFileCard(`This ${deviceNoun} can't ${verb} this kind of ${thing}.`, { hint });
    }
    return renderFileCard(words(`Can't reach ${machine} right now.`), again);
  }

  function renderWaiting() {
    if (cutOff) return html`<${CutOff} />`;
    if (unread) return renderErrorCard(unread);
    return html`<span class="viewer-wait" role="status"><span class="viewer-hidden-label">Loading…</span></span>`;
  }

  function renderStage() {
    if (category === 'image') {
      if (mediaError) return renderErrorCard(mediaError);
      if (!mediaUrl) return renderWaiting();
      const shown = shownImage === mediaUrl;
      return html`
        ${shown ? null : renderWaiting()}
        <img
          key=${fileKey}
          ref=${imgRef}
          class=${shown ? 'viewer-img shown' : 'viewer-img'}
          src=${mediaUrl}
          alt=${name}
          draggable="false"
          onLoad=${() => setShownImage(mediaUrl)}
          onError=${(e) => handleMediaElementError('image', fileKey, mediaUrl, e.currentTarget)}
        />
        ${stepButton('prev', 'Previous picture', 'btn icon viewer-step prev')}
        ${stepButton('next', 'Next picture', 'btn icon viewer-step next')}
        ${activeMedia.isMachinePreview ? html`<span class="viewer-preview-note">Preview</span>` : null}
      `;
    }

    if (category === 'video' || category === 'audio') {
      if (skipMediaPlayer) {
        const what = ext ? `${ext.toUpperCase()} ${category}` : `this kind of ${category}`;
        return renderFileCard(`This ${deviceNoun} can't play ${what}.`);
      }
      return mediaError ? renderErrorCard(mediaError) : renderWaiting();
    }

    if (category === 'text' || isExtensionlessProbe) {
      if (activeText.error) return renderErrorCard(activeText.error);
      if (activeText.binary) {
        return renderFileCard(isExtensionlessProbe ? facts.join(', ') : "This isn't plain text.");
      }
      if (!activeText.first) return renderWaiting();
      const readerKey = JSON.stringify([fileKey, activeText.first.size]);
      return html`
        <${TextReader}
          key=${fileKey}
          positionKey=${readerKey}
          first=${activeText.first}
          read=${readMoreText}
          storage=${safeStorage()}
          prose=${['md', 'markdown', 'rst'].includes(ext)}
          toolsOpen=${textToolsOpen}
        />
      `;
    }

    return unread ? renderErrorCard(unread) : renderFileCard(facts.join(', '));
  }

  // One line over the content: the fetch for another app, why it failed, or a short confirmation.
  // A card tells the first two itself.
  function renderNote() {
    let note = null;
    if (!cardActions && staging) {
      note = {
        text: openProgressLabel(),
        track: renderOpenTrack(),
        actions: activeOpen.status === 'paused' ? [ACTIONS.resume, ACTIONS.cancel] : [ACTIONS.cancel],
      };
    } else if (!cardActions && activeOpen.status === 'error') {
      const failed = describeOpenError();
      note = {
        text: failed.said,
        hint: failed.hint,
        error: true,
        actions: failed.actions.filter((a) => a.key !== 'retry'),
        dismiss: () => setOpenState(makeIdleOpenState(fileKey)),
      };
    } else if (viewerNotice && viewerNotice.key === fileKey) {
      note = {
        text: viewerNotice.text,
        error: viewerNotice.tone === 'error',
        late: viewerNotice.tone === 'waiting',
        actions: [],
        dismiss: viewerNotice.tone === 'waiting' ? null : () => setViewerNotice(null),
      };
    }
    if (!note) return null;
    return html`
      <div class=${`viewer-open-banner${note.error ? ' error' : ''}${note.late ? ' late' : ''}`} role=${note.error ? 'alert' : 'status'}>
        <span class="viewer-open-banner-copy">
          ${note.text}
          ${note.hint ? html`<small>${note.hint}</small>` : null}
        </span>
        ${note.actions.map(
          (a) => html`<button key=${a.key} type="button" class="btn small quiet" onClick=${a.run}>${a.label}</button>`,
        )}
        ${note.dismiss
          ? html`
              <button type="button" class="btn icon" aria-label="Dismiss" onClick=${note.dismiss}>
                <${Icon} name="close" />
              </button>
            `
          : null}
        ${note.track || null}
      </div>
    `;
  }

  const isMedia = category === 'image' || category === 'video' || category === 'audio';
  const stage = usingCustomPlayer ? null : renderStage();
  const isReading = !isMedia && !cardActions && Boolean(activeText.first);
  // The action bar belongs to a picture or a text. Cards carry their own actions, and a player
  // keeps its edges for playing.
  const hasBar =
    !usingCustomPlayer &&
    !cardActions &&
    (isReading || (category === 'image' && Boolean(mediaUrl))) &&
    (can.star || can.download || can.send || can.open);
  const position =
    category === 'image' && siblingIndex >= 0 && pictureSiblings.length > 1
      ? `${siblingIndex + 1} of ${pictureSiblings.length}${moreSiblings ? '+' : ''}`
      : '';

  const viewerCls = [
    'viewer',
    usingCustomPlayer ? 'player-viewer' : '',
    isMedia ? '' : 'paper',
    isReading ? 'reader-viewer' : '',
    hasBar ? 'has-bar' : '',
    effectiveChromeHidden && !usingCustomPlayer ? 'chrome-hidden' : '',
    pipActive ? 'pip-active' : '',
  ]
    .filter(Boolean)
    .join(' ');
  const expectedKey = fileKey;
  const expectedUrl = mediaUrl;
  const openBanner = renderNote();
  const inFullscreenByButton = fullscreenState.active && fullscreenState.source === 'button';

  // The menu lists what is not already on screen.
  const offScreen = (key) => can[key] && !hasBar && !cardActions?.has(key);

  async function runOutsideFullscreen(fn) {
    setMoreOpen(false);
    // What comes next may have a history entry of its own, so the menu's has to be gone.
    await new Promise((gone) => afterSheets(gone));
    if (fullscreenController.getState().active) {
      await fullscreenController.leave();
    }
    if (fn) fn();
  }

  return html`
    <div ref=${viewerRef} class=${viewerCls} role="dialog" aria-modal="true" aria-label=${name} tabIndex="-1">
      ${useVideoPlayer
        ? html`
            <${VideoPlayer}
              machine=${machine}
              path=${path}
              entry=${effectiveEntry}
              name=${name}
              mediaUrl=${expectedUrl}
              mediaLoading=${mediaLoading || !expectedUrl}
              mediaRef=${videoRef}
              siblings=${siblings}
              link=${link}
              viewerRef=${viewerRef}
              fullscreenController=${fullscreenController}
              fullscreenState=${fullscreenState}
              moreOpen=${moreOpen}
              onOpenMore=${() => setMoreOpen(true)}
              onClose=${handleClose}
              onNavigateSibling=${onNavigateSibling}
              onZoomActionChange=${setVideoZoomAction}
              onPipActiveChange=${handlePipActiveChange}
              onMediaLoadedMetadata=${(el) => applyPendingResume(expectedKey, expectedUrl, el)}
              onMediaTime=${(el) => noteMediaTime(expectedKey, el)}
              onMediaPlay=${(el) => noteMediaPlay(expectedKey, el)}
              onMediaPause=${(el) => noteMediaPause(expectedKey, el)}
              onMediaEnded=${(el) => handleMediaEnded(expectedKey, expectedUrl, el)}
              onMediaPipDismiss=${(el) => handleMediaPipDismiss(expectedKey, expectedUrl, el)}
              onBeforeSeek=${(target, el) =>
                expectedUrl ? handleBeforeVideoSeek(expectedKey, expectedUrl, target, el) : false}
              onBeforePlay=${(el) => {
                musicController?.pause?.();
                return expectedUrl ? handleBeforeResumePlay('video', expectedKey, expectedUrl, el) : false;
              }}
              onMediaError=${(el) =>
                expectedUrl ? handleMediaElementError('video', expectedKey, expectedUrl, el) : false}
            />
            ${openBanner}
          `
        : useMusicPlayer
          ? html`
              <${MusicPlayer}
                musicController=${musicController}
                musicState=${musicState}
                name=${name}
                moreOpen=${moreOpen}
                transitionFromRect=${transitionFromRect}
                onConsumeTransitionRect=${onConsumeTransitionRect}
                onOpenMore=${() => setMoreOpen(true)}
                onClose=${handleClose}
              />
              ${openBanner}
            `
          : html`
              <div class="viewer-top">
                <button
                  type="button"
                  class="btn icon"
                  aria-label=${inFullscreenByButton ? 'Back' : 'Close'}
                  onClick=${() => (inFullscreenByButton ? fullscreenController.leave() : handleClose())}
                >
                  <${Icon} name=${inFullscreenByButton ? 'back' : 'close'} />
                </button>
                ${cardActions
                  ? html`<span class="name">${position ? html`<small>${position}</small>` : null}</span>`
                  : html`
                      <span class="name" role="heading" aria-level="2" aria-label=${name} title=${name}>
                        <${FileNameSingle} name=${name} lines=${1} titleOnHover=${false} />
                        ${position ? html`<small>${position}</small>` : null}
                      </span>
                    `}
                ${hasBar
                  ? html`
                      <div class="viewer-bar">
                        <div class="bar4">
                          ${can.star
                            ? html`
                                <button
                                  type="button"
                                  class=${isStarred ? 'active' : ''}
                                  aria-pressed=${isStarred ? 'true' : 'false'}
                                  title=${isStarred ? 'Starred' : 'Star'}
                                  onClick=${() => onToggleStar(effectiveEntry)}
                                >
                                  <${Icon} name="star" /><span>${isStarred ? 'Starred' : 'Star'}</span>
                                </button>
                              `
                            : null}
                          ${can.download
                            ? html`
                                <button type="button" title="Download" onClick=${handleDownloadClick}>
                                  <${Icon} name="download" /><span>Download</span>
                                </button>
                              `
                            : null}
                          ${can.send
                            ? html`
                                <button
                                  type="button"
                                  title="Send to"
                                  onClick=${() => runOutsideFullscreen(() => onSendTo([effectiveEntry]))}
                                >
                                  <${Icon} name="send" /><span>Send to</span>
                                </button>
                              `
                            : null}
                          ${can.open
                            ? html`
                                <button
                                  type="button"
                                  title="Open in another app"
                                  disabled=${staging}
                                  aria-busy=${openingInPlace ? 'true' : null}
                                  onClick=${handleOpenExternally}
                                >
                                  <${Icon} name="open-external" />
                                  <span>Open in…</span>
                                </button>
                              `
                            : null}
                        </div>
                      </div>
                    `
                  : null}
                ${isReading
                  ? html`
                      <button
                        type="button"
                        class="btn icon viewer-aa"
                        aria-label="Text settings"
                        aria-expanded=${textToolsOpen ? 'true' : 'false'}
                        title="Text settings"
                        onClick=${() => setTextToolsOpen((v) => !v)}
                      >
                        Aa
                      </button>
                    `
                  : null}
                ${isViewerFullscreen
                  ? html`
                      <button
                        type="button"
                        class="btn icon"
                        aria-label="Exit full screen"
                        onClick=${() => fullscreenController.leave()}
                      >
                        <${Icon} name="exit-fullscreen" />
                      </button>
                    `
                  : null}
                <button
                  type="button"
                  class="btn icon"
                  aria-label="More options"
                  onClick=${() => setMoreOpen(true)}
                >
                  <${Icon} name="more" />
                </button>
              </div>

              <div
                class=${isReading ? 'viewer-stage text-reader' : 'viewer-stage'}
                onPointerDown=${onStagePointerDown}
                onPointerMove=${onStagePointerMove}
                onPointerUp=${onStagePointerUp}
                onPointerCancel=${onStagePointerCancel}
                onWheel=${onStageWheel}
              >
                ${stage}
              </div>
              ${openBanner}
            `}

      ${moreOpen
        ? html`
            <${Sheet} title=${name} className="viewer-menu" entry=${false} step="menu"
              onBack=${() => setMoreOpen(false)} onClose=${() => setMoreOpen(false)}>
              ${technical
                ? html`
                    <dl class="kv">
                      <dt>category</dt>
                      <dd>${`${category} (${mime})`}</dd>
                      ${effectiveEntry.size != null
                        ? html`
                            <dt>size</dt>
                            <dd>${`${formatBytes(effectiveEntry.size)} (${effectiveEntry.size} bytes)`}</dd>
                          `
                        : null}
                      ${effectiveEntry.mtime
                        ? html`
                            <dt>mtime</dt>
                            <dd>${effectiveEntry.mtime}</dd>
                          `
                        : null}
                      <dt>machine</dt>
                      <dd>${machine}</dd>
                      <dt>path</dt>
                      <dd>${path}</dd>
                      ${activeHash
                        ? html`
                            <dt>hash</dt>
                            <dd>${activeHash}</dd>
                          `
                        : null}
                    </dl>
                  `
                : html`
                    <p class="sheet-sub">
                      ${[
                        ...facts,
                        effectiveEntry.mtime ? `changed ${formatRelativeTime(effectiveEntry.mtime)}` : null,
                        `on ${machine}`,
                      ]
                        .filter(Boolean)
                        .join(', ')}
                    </p>
                  `}
              ${useMusicPlayer
                ? html`
                    <div class="viewer-menu-speed">
                      <span id="viewer-speed-label">Speed</span>
                      <${Choices}
                        className="seg music-speed-chips"
                        aria-labelledby="viewer-speed-label"
                        value=${musicState?.playbackRate ?? 1}
                        onChange=${(rate) => musicController?.setPlaybackRate?.(rate)}
                        options=${PLAYBACK_SPEEDS.map((rate) => ({ value: rate, label: formatSpeed(rate) }))}
                      />
                    </div>
                  `
                : null}
              <div class="list">
                ${useVideoPlayer && isViewerFullscreen && videoZoomAction?.available
                  ? menuRow(videoZoomAction.mode === 'fill' ? 'Fit to screen' : 'Zoom to fill', () => {
                      setMoreOpen(false);
                      videoZoomAction.toggle?.();
                    })
                  : null}
                ${offScreen('open') && !staging && !openingInPlace
                  ? menuRow('Open in another app', () => runOutsideFullscreen(handleOpenExternally))
                  : null}
                ${offScreen('download')
                  ? menuRow('Download', () => runOutsideFullscreen(handleDownloadClick))
                  : null}
                ${offScreen('send')
                  ? menuRow('Send to', () => runOutsideFullscreen(() => onSendTo([effectiveEntry])))
                  : null}
                ${offScreen('star')
                  ? menuRow(isStarred ? 'Remove star' : 'Star', () => {
                      setMoreOpen(false);
                      onToggleStar(effectiveEntry);
                    })
                  : null}
                ${can.pin
                  ? menuRow(isPinned ? 'Unpin from Files' : 'Pin to Files', () => {
                      setMoreOpen(false);
                      onTogglePin(effectiveEntry);
                    })
                  : null}
                ${can.reveal && !cardActions?.has('reveal')
                  ? menuRow(revealLabel(), () => runOutsideFullscreen(handleReveal))
                  : null}
                <${CopyRow} text=${name} label="Copy name" />
                ${technical ? html`<${CopyRow} text=${`${machine}:${path}`} label="Copy path" />` : null}
                ${can.rename ? menuRow('Rename', () => runOutsideFullscreen(() => onRename(effectiveEntry))) : null}
                ${can.remove
                  ? menuRow('Delete', () => runOutsideFullscreen(() => onDelete([effectiveEntry])), 'row destroys')
                  : null}
              </div>
            </${Sheet}>
          `
        : null}
    </div>
  `;
}
