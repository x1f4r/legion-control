import { html, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { readTextWrapPreference, writeTextWrapPreference } from '../lib/files-store.js';
import { plainErrorMessage } from '../lib/errors.js';
import { isSilence } from '../lib/fleet.js';
import { formatBytes } from '../lib/format.js';
import {
  TEXT_CHUNK_BYTES,
  readReaderSettings,
  readTextRange,
  saveReaderSettings,
} from '../lib/text-reader.js';
import { useAskAgain } from './common.js';

export function TextReader({ first, positionKey, read, storage, prose, toolsOpen = false }) {
  const [settings] = useState(() => readReaderSettings(storage));
  const [size, setSize] = useState(settings.fontSize);
  const latestSize = useRef(size);
  latestSize.current = size;
  const [wrap, setWrap] = useState(() => readTextWrapPreference(storage, prose));
  const [pages, setPages] = useState([first]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const [seeking, setSeeking] = useState(null);
  const [percent, setPercent] = useState(0);
  // Clear on release too. Native ranges omit change when dragged back to the start.
  const [drag, setDrag] = useState(null);
  const dragStart = useRef(null);
  const scroller = useRef(null);
  const position = useRef(0);
  const restoring = useRef(null);
  const pending = useRef(null);
  const request = useRef(null);
  const wanted = useRef([]);
  const scrolling = useRef(false);
  const [scrollable, setScrollable] = useState(false);
  const start = pages[0].offset;
  const end = pages[pages.length - 1].end;
  const total = Math.max(pages[0].size, pages[pages.length - 1].size);
  const hasMore = end < total;

  function updatePosition() {
    const el = scroller.current;
    const max = el.scrollHeight - el.clientHeight;
    setScrollable(max > 0 || total > end - start);
    const fraction = max > 0 ? Math.max(0, Math.min(1, el.scrollTop / max)) : 0;
    position.current = total ? (start + fraction * (end - start)) / total : 0;
    setPercent(position.current === 1 ? 100 : Math.min(99, Math.round(position.current * 100)));
  }

  // Only a new scroll gesture can start a read. Layout, resume, seeking, and a short
  // (e.g. single-line) page cannot turn opening a file into a download loop.
  function onScroll() {
    const el = scroller.current;
    const prev = position.current;
    updatePosition();
    if (error && prev !== position.current) {
      restoring.current = null;
      // Who reads on here is not taken elsewhere later.
      if (wanted.current[0] === 'seek') setError(null);
    }
    if (scrolling.current && hasMore && !error && !request.current && position.current > prev &&
        el.scrollHeight > 2 * el.clientHeight && el.scrollTop + 1.75 * el.clientHeight >= el.scrollHeight) {
      load('after');
    }
  }

  function scrollToPosition(value) {
    const el = scroller.current;
    const fraction = (value * total - start) / (end - start || 1);
    el.scrollTop = Math.round(fraction * (el.scrollHeight - el.clientHeight));
    updatePosition();
  }

  // Keep the text bounded even when stepping through a multi-gigabyte log. A neighbouring
  // page overlaps the previous view, so a line split across a read is still readable.
  async function load(direction, target) {
    if (request.current) return;
    scrolling.current = false;
    if (direction === 'seek') setSeeking(Math.round(target * 100));
    else restoring.current = null;
    const before = direction === 'before';
    const after = direction === 'after';
    const offset = before
      ? Math.max(0, start - TEXT_CHUNK_BYTES)
      : after
        ? end
        : Math.max(0, Math.min(total - TEXT_CHUNK_BYTES, Math.round(target * total - TEXT_CHUNK_BYTES / 2)));
    const limit = before ? start : offset + TEXT_CHUNK_BYTES;
    const ctrl = new AbortController();
    request.current = ctrl;
    setBusy(true);
    wanted.current = [direction, target];
    try {
      const readRange = (at, length) => read(at, length, ctrl.signal);
      // A replacement log can have the same size and identical lines at the seam.
      // Read both pages together and verify every character we plan to keep.
      const kept = after ? pages.at(-1) : pages[0];
      let page = await readTextRange(readRange, after ? kept.offset : offset,
        before ? kept.end : limit, total, !after);
      if (after || before) {
        const edge = kept.content;
        const matches = after ? page.content.startsWith(edge) && page.end > end
          : page.content.endsWith(edge) && page.end === kept.end;
        if (!matches) throw new Error('The file changed. Close it and open it again.');
        page = after ? { ...page, offset, content: page.content.slice(edge.length) }
          : { ...page, end: start, content: page.content.slice(0, page.content.length - edge.length) };
      }
      // A log can grow between reads. Follow its new end once, never chase a live writer.
      if (target === 1 && page.end < page.size && !ctrl.signal.aborted) {
        const tail = Math.max(0, page.size - TEXT_CHUNK_BYTES);
        page = await readTextRange(readRange, tail, page.size, page.size, true);
      }
      if (ctrl.signal.aborted) return;
      setError(null);
      const el = scroller.current;
      scrolling.current = false;
      if (before || after) {
        // A slow read may finish after the reader has scrolled back into the page
        // we would evict. Keep that page, and read ahead on the next approach.
        if (after && pages.length > 1 && el.scrollTop + 3 * el.clientHeight < el.scrollHeight) return;
        const node = el.querySelector(after ? 'pre span:last-child' : 'pre span:first-child');
        pending.current = { anchor: kept.offset, top: node.getBoundingClientRect().top };
        setPages(after ? [kept, page] : [page, kept]);
      } else {
        // Keep the byte selected when the request began, even if a log grew meanwhile.
        pending.current = { target: target === 1 ? 1 : target * total / page.size };
        setPages([page]);
      }
    } catch (err) {
      if (!ctrl.signal.aborted) setError(err);
    } finally {
      if (request.current === ctrl) {
        request.current = null;
        setSeeking(null);
        setBusy(false);
      }
    }
  }

  useAskAgain(error?.code && isSilence(error) ? error : null, () => load(...wanted.current));

  function seek(value, refreshEnd = false) {
    restoring.current = null;
    scrolling.current = false;
    setDrag(null);
    if (request.current) {
      request.current.abort();
      request.current = null;
      setBusy(false);
    }
    if (!error && !refreshEnd && value * total >= start && value * total <= end) {
      setSeeking(null);
      scrollToPosition(value);
    } else load('seek', value);
  }

  useLayoutEffect(() => {
    // Only once: what is read again beneath it never moves an open reader.
    const saved = settings.positions.find((item) => item?.key === positionKey)?.progress;
    if (Number.isFinite(saved) && saved > 0 && saved <= 1) {
      seek(saved);
      // A slow remote seek may still be pending when the viewer closes.
      if (request.current) restoring.current = saved;
    }
    const persist = () => saveReaderSettings(
      storage, positionKey, latestSize.current, restoring.current ?? position.current,
    );
    window.addEventListener('pagehide', persist);
    return () => {
      request.current?.abort();
      request.current = null;
      window.removeEventListener('pagehide', persist);
      persist();
    };
  }, []);

  useLayoutEffect(() => {
    const el = scroller.current;
    const next = pending.current;
    pending.current = null;
    if (next?.target != null) restoring.current = null;
    const rect = next?.range && el.contains(next.range.startContainer)
      ? next.range.getBoundingClientRect() : null;
    if (rect?.height > 0) {
      el.scrollTop += rect.top - el.getBoundingClientRect().top - next.top;
      updatePosition();
    } else if (next?.anchor != null) {
      const kept = el.querySelector('[data-offset="' + next.anchor + '"]');
      el.scrollTop += kept.getBoundingClientRect().top - next.top;
      updatePosition();
    } else {
      scrollToPosition(next?.target ?? position.current);
    }
    // A percentage alone loses the visible line when a narrow screen rewraps a log.
    // Scroll events already coalesce to the display frame. Record the line before
    // an immediate rotation can reflow it, including during momentum scrolling.
    let width = el.clientWidth;
    let line = visibleLine();
    function remember() {
      if (el.clientWidth === width) line = visibleLine();
    }
    const observer = new ResizeObserver(() => {
      scrolling.current = false;
      const rect = el.clientWidth !== width && line?.range.getBoundingClientRect();
      if (rect?.height > 0) {
        el.scrollTop += rect.top - el.getBoundingClientRect().top - line.top;
        updatePosition();
      } else scrollToPosition(position.current);
      width = el.clientWidth;
      line = visibleLine();
    });
    observer.observe(el);
    el.addEventListener('scroll', remember);
    return () => {
      el.removeEventListener('scroll', remember);
      observer.disconnect();
    };
  }, [pages, size, wrap]);

  useLayoutEffect(() => {
    function onKey(e) {
      if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey || document.querySelector('.scrim')) return;
      if (e.target.closest?.('input, textarea, select, [contenteditable], .reader-error')) return;
      const el = scroller.current;
      if (e.key === 'Home') seek(0);
      else if (e.key === 'End') {
        if (!e.repeat) seek(1, true);
      }
      else if (e.key === 'PageDown' || e.key === 'PageUp') {
        scrolling.current = true;
        el.scrollTop += (e.key === 'PageDown' ? 1 : -1) * Math.max(1, el.clientHeight - 2 * size);
      } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        scrolling.current = true;
        el.scrollTop += (e.key === 'ArrowDown' ? 1 : -1) * size * 1.6;
      } else return;
      e.preventDefault();
    }
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [pages, size]);

  // Hold a visible character still when the line breaks change. Fall back to the
  // current fraction on engines without either caret hit-testing API.
  function visibleLine() {
    const el = scroller.current;
    if (!el.scrollTop || el.scrollTop + el.clientHeight >= el.scrollHeight) return;
    const pre = el.querySelector('pre');
    const x = Math.max(el.getBoundingClientRect().left, pre.getBoundingClientRect().left) + 20;
    const y = el.getBoundingClientRect().top + size;
    const point = document.caretPositionFromPoint?.(x, y);
    const fallback = point ? null : document.caretRangeFromPoint?.(x, y);
    const node = point?.offsetNode ?? fallback?.startContainer;
    const offset = point?.offset ?? fallback?.startOffset;
    if (node?.nodeType !== Node.TEXT_NODE || !pre.contains(node) ||
        !Number.isInteger(offset) || offset < 0 || offset >= node.length) return;
    // Measure a character, since a collapsed caret can have no rectangle in WebKit.
    const range = document.createRange();
    range.setStart(node, offset);
    range.setEnd(node, offset + 1);
    const rect = range.getBoundingClientRect();
    if (rect.height > 0) return { range, top: rect.top - el.getBoundingClientRect().top };
  }

  function rememberLine() {
    scrolling.current = false;
    pending.current = visibleLine();
  }

  function changeSize(next) {
    rememberLine();
    setSize(next);
  }

  const shown = drag ?? seeking ?? percent;
  return html`
    ${toolsOpen
      ? html`
          <div class="viewer-text-tools" role="group" aria-label="Text settings">
            <button type="button" class="btn reader-size smaller" aria-label="Decrease text size"
              disabled=${size <= 12} onClick=${() => changeSize(size - 2)}>A</button>
            <button type="button" class="btn reader-size larger" aria-label="Increase text size"
              disabled=${size >= 28} onClick=${() => changeSize(size + 2)}>A</button>
            <button type="button" class="btn reader-wrap" aria-pressed=${String(wrap)} onClick=${() => {
              rememberLine();
              writeTextWrapPreference(storage, !wrap, prose);
              setWrap(!wrap);
            }}>Wrap lines</button>
          </div>
        `
      : null}
    <div class="reader-scroll" ref=${scroller} tabindex="0" role="region" aria-label="File contents"
      onWheel=${(e) => { scrolling.current = e.deltaY > 0; }}
      onPointerDown=${(e) => { scrolling.current = e.pointerType === 'touch' || e.target === scroller.current; }}
      onScroll=${onScroll} aria-busy=${String(busy)}>
      ${start ? html`<div class="viewer-text-foot">
        <button type="button" class="btn" disabled=${busy} onClick=${() => load('before')}>Load previous</button>
      </div>` : null}
      <pre class=${'viewer-text' + (wrap ? '' : ' nowrap') + (prose ? ' prose' : '') + (total ? '' : ' empty')}
        style=${{ fontSize: size + 'px' }}>${total ? pages.map((page) => html`<span
          key=${page.offset} data-offset=${page.offset}>${page.content}</span>`) : 'Empty file'}</pre>
      ${hasMore ? html`<div class="viewer-text-foot">
        <button type="button" class="btn" disabled=${busy} aria-busy=${busy ? 'true' : undefined} onClick=${() => load('after')}>
          Load more
        </button>
      </div>` : null}
    </div>
    ${error ? html`<div class="reader-error" role="alert" tabindex="0">${error.code === 'not_found' ? 'This file is no longer available.'
      : plainErrorMessage(error, 'Could not load more text. Try again.')}</div>` : null}
    ${scrollable
      ? html`
          <div class="viewer-text-bar">
            <input
              type="range" min="0" max="100" step="1" value=${shown}
              aria-label="Reading position" aria-valuetext=${`${shown}%`}
              tabindex="0"
              ref=${(el) => el?.style.setProperty('--v', `${shown}%`)}
              onPointerDown=${(e) => { dragStart.current = e.currentTarget.value; }}
              onInput=${(e) => setDrag(e.currentTarget.valueAsNumber)}
              onPointerUp=${(e) => {
                if (e.currentTarget.value === dragStart.current) setDrag(null);
              }}
              onChange=${(e) => seek(Number(e.target.value) / 100)}
              onPointerCancel=${() => setDrag(null)}
            />
            <span class=${start || hasMore ? 'reader-percent partial' : 'reader-percent'}>
              ${seeking != null
                ? html`<span role="status">Loading ${seeking}%…</span>`
                : html`<span>${shown}%</span>${start || hasMore ? ` of ${formatBytes(total)}` : ''}`}
            </span>
          </div>
        `
      : null}
  `;
}
