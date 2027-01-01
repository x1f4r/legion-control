// Inline SVG symbols shared across the shell, machine parts, Files, and settings.
// All icons sit on a 24x24 grid with >= 2 px padding, 2 px stroke for outline glyphs,
// solid fills for transport controls and `more`, and optical centring within 0.35 px.

import { html } from './vendor/preact-htm.js';

export function IconSprite() {
  return html`
    <svg class="sprite" aria-hidden="true">
      <symbol id="i-search" viewBox="0 0 24 24" stroke-width="1.75">
        <circle cx="10.75" cy="10.75" r="7" />
        <path d="m16 16 4.9 4.9" />
      </symbol>
      <symbol id="i-machines" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="4" y="4" width="16" height="6.5" rx="2" />
        <rect x="4" y="13.5" width="16" height="6.5" rx="2" />
        <path d="M7.5 7.25h.01M7.5 16.75h.01" />
      </symbol>
      <symbol id="i-activity" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3 12h4l2.5-7 5 14 2.5-7h4" />
      </symbol>
      <symbol id="i-actions" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M13.5 3 5.5 13.5h6l-1 7.5 8-10.5h-6z" />
      </symbol>
      <symbol id="i-speed" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4.6 18a9 9 0 1 1 14.8 0H4.6ZM12 14l4-6" />
        <circle cx="12" cy="14" r="1" />
      </symbol>
      <symbol id="i-timer" viewBox="0 0 24 24" stroke-width="1.75">
        <circle cx="12" cy="12" r="9" />
        <path d="M12 7v5l3 2" />
      </symbol>
      <symbol id="i-stop" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="6" y="6" width="12" height="12" rx="2.5" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-close" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="m6 6 12 12M18 6 6 18" />
      </symbol>
      <symbol id="i-gear" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M9.78 5.89L10.11 3.10A9.1 9.1 0 0 1 13.89 3.10L14.22 5.89A6.5 6.5 0 0 1 16.18 7.02L18.76 5.91A9.1 9.1 0 0 1 20.65 9.19L18.40 10.87A6.5 6.5 0 0 1 18.40 13.13L20.65 14.81A9.1 9.1 0 0 1 18.76 18.09L16.18 16.98A6.5 6.5 0 0 1 14.22 18.11L13.89 20.90A9.1 9.1 0 0 1 10.11 20.90L9.78 18.11A6.5 6.5 0 0 1 7.82 16.98L5.24 18.09A9.1 9.1 0 0 1 3.35 14.81L5.60 13.13A6.5 6.5 0 0 1 5.60 10.87L3.35 9.19A9.1 9.1 0 0 1 5.24 5.91L7.82 7.02A6.5 6.5 0 0 1 9.78 5.89z" />
        <circle cx="12" cy="12" r="2.7" />
      </symbol>
      <symbol id="i-back" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M15.7 4 7.7 12l8 8" />
      </symbol>
      <symbol id="i-down" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4 8.3l8 8 8-8" />
      </symbol>
      <symbol id="i-overview" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="3" y="8.8" width="3.4" height="9.2" rx="1" />
        <rect x="9.9" y="3.4" width="3.4" height="14.6" rx="1" />
        <rect x="16.8" y="6.4" width="3.4" height="11.6" rx="1" />
      </symbol>
      <symbol id="i-files" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3.2 6.5a2 2 0 0 1 2-2h5.2l2 2H19a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5.2a2 2 0 0 1-2-2z" />
      </symbol>
      <symbol id="i-power" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M12 3v7" />
        <path data-part="ring" data-cx="12" data-cy="12" d="M6.2 6.2a8.2 8.2 0 1 0 11.6 0" />
      </symbol>
      <symbol id="i-more" viewBox="0 0 24 24" stroke-width="1.75">
        <circle cx="5" cy="12" r="2" fill="currentColor" stroke="none" />
        <circle cx="12" cy="12" r="2" fill="currentColor" stroke="none" />
        <circle cx="19" cy="12" r="2" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-copy" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="8.5" y="8.5" width="11.5" height="11.5" rx="2" />
        <path d="M15.5 4.5H6a2 2 0 0 0-2 2v9.5" />
      </symbol>
      <symbol id="i-refresh" viewBox="0 0 24 24" stroke-width="1.75">
        <path data-part="ring" data-cx="12" data-cy="12" d="M20.5 12a8.5 8.5 0 1 1-2.5-6" />
        <path d="M20.5 3.5V8H16" />
      </symbol>
      <symbol id="i-video" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="3" y="5" width="18" height="14" rx="2.5" />
        <path d="m10 9 5.2 3-5.2 3z" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-image" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="3" y="5" width="18" height="14" rx="2.5" />
        <circle cx="9.2" cy="9.2" r="1.4" />
        <path d="m4.5 16.8 4.8-4.6 2.8 2.4 3.4-3.6L20 15.5" />
      </symbol>
      <symbol id="i-music" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M8.3 17.1V5.6l10-2v11.5" />
        <circle cx="5.8" cy="17.1" r="2.5" />
        <circle cx="15.8" cy="15.1" r="2.5" />
      </symbol>
      <symbol id="i-doc" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M13.4 3H7.2a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h9.6a2 2 0 0 0 2-2V8.4z" />
        <path d="M13.4 3v3.4a2 2 0 0 0 2 2h3.4M9 12.4h6M9 16.2h4" />
      </symbol>
      <symbol id="i-archive" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="3" y="5.3" width="18" height="4" rx="1" />
        <path d="M4.5 9.3v9.5a1.5 1.5 0 0 0 1.5 1.5h12a1.5 1.5 0 0 0 1.5-1.5V9.3" />
        <path d="M9.5 14.8h5" />
      </symbol>
      <symbol id="i-grid" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="4" y="4" width="6.5" height="6.5" rx="1.5" />
        <rect x="13.5" y="4" width="6.5" height="6.5" rx="1.5" />
        <rect x="4" y="13.5" width="6.5" height="6.5" rx="1.5" />
        <rect x="13.5" y="13.5" width="6.5" height="6.5" rx="1.5" />
      </symbol>
      <symbol id="i-list" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3.5 6.5h17M3.5 12h17M3.5 17.5h17" />
      </symbol>
      <symbol id="i-sort" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4 8.2h16M6.25 13.2h11.5M8.5 18.2h7" />
      </symbol>
      <symbol id="i-download" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M12 3.2v9.8M7.2 8.2 12 13l4.8-4.8M6.5 17.6h11" />
      </symbol>
      <symbol id="i-upload" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M12 14.6V4M7.2 8.8 12 4 16.8 8.8M6.5 19.3h11" />
      </symbol>
      <symbol id="i-send" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3 12h10.8M8.8 7 13.8 12l-5 5M18 7v10" />
      </symbol>
      <symbol id="i-open-external" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M10.3 4.7h-4a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h11a2 2 0 0 0 2-2v-4" />
        <path d="M10.8 13.2 19.3 4.7M14.3 4.7h5v5" />
      </symbol>
      <symbol id="i-star" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="m12 2.9 2.7 5.5 6 .9-4.3 4.2 1 6-5.4-2.9-5.4 2.9 1-6-4.3-4.2 6-.9z" />
      </symbol>
      <symbol id="i-bin" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4.2 6.8h15.6M8.8 6.8V5a2 2 0 0 1 2-2h2.4a2 2 0 0 1 2 2v1.8" />
        <path d="m6.2 6.8.8 12.1a2.2 2.2 0 0 0 2.2 2.1h5.6a2.2 2.2 0 0 0 2.2-2.1l.8-12.1M10.2 11.4v5.2M13.8 11.4v5.2" />
      </symbol>
      <symbol id="i-sync" viewBox="0 0 24 24" stroke-width="1.75">
        <path data-part="ring" data-cx="12" data-cy="12" d="M3.5 12a8.5 8.5 0 0 1 14.5-6l1.5 1.5M20.5 12a8.5 8.5 0 0 1-14.5 6L4.5 16.5" />
        <path d="M19.5 3.5V8H15M4.5 20.5V16H9" />
      </symbol>
      <symbol id="i-pause" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="6" y="5" width="4" height="14" rx="1" fill="currentColor" stroke="none" />
        <rect x="14" y="5" width="4" height="14" rx="1" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-play" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M7.5 4.2 21 12 7.5 19.8z" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-prev" viewBox="0 0 24 24" stroke-width="1.75">
        <rect x="3.8" y="5" width="2.5" height="14" rx="1" fill="currentColor" stroke="none" />
        <path d="M18.8 5 7.5 12l11.3 7z" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-next" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M5.2 5 16.5 12 5.2 19z" fill="currentColor" stroke="none" />
        <rect x="17.7" y="5" width="2.5" height="14" rx="1" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-skip-back-10" viewBox="0 0 24 24" stroke-width="1.75">
        <path data-part="circle" data-cx="12" data-cy="12" d="M12 4.6a7.4 7.4 0 1 1-6.409 3.7" />
        <path data-part="arrow" d="M14.2 3 12 4.6l2.2 1.8" />
        <g data-part="digits" stroke-width="1.95">
          <path d="M8.5 10.6 9.8 9.4v5.2" />
          <rect x="12.2" y="9.4" width="3.3" height="5.2" rx="1.6" />
        </g>
      </symbol>
      <symbol id="i-skip-fwd-10" viewBox="0 0 24 24" stroke-width="1.75">
        <path data-part="circle" data-cx="12" data-cy="12" d="M12 4.6a7.4 7.4 0 1 0 6.409 3.7" />
        <path data-part="arrow" d="M9.8 3 12 4.6 9.8 6.4" />
        <g data-part="digits" stroke-width="1.95">
          <path d="M8.5 10.6 9.8 9.4v5.2" />
          <rect x="12.2" y="9.4" width="3.3" height="5.2" rx="1.6" />
        </g>
      </symbol>
      <symbol id="i-fast-forward" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M5.1 5.5 13.3 12 5.1 18.5z" fill="currentColor" stroke="none" />
        <path d="M13.3 5.5 21.5 12 13.3 18.5z" fill="currentColor" stroke="none" />
      </symbol>
      <symbol id="i-fullscreen" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4 9V5.5A1.5 1.5 0 0 1 5.5 4H9M15 4h3.5A1.5 1.5 0 0 1 20 5.5V9M20 15v3.5a1.5 1.5 0 0 1-1.5 1.5H15M9 20H5.5A1.5 1.5 0 0 1 4 18.5V15" />
      </symbol>
      <symbol id="i-exit-fullscreen" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M9 4v3.5A1.5 1.5 0 0 1 7.5 9H4M20 9h-3.5A1.5 1.5 0 0 1 15 7.5V4M15 20v-3.5a1.5 1.5 0 0 1 1.5-1.5H20M4 15h3.5A1.5 1.5 0 0 1 9 16.5V20" />
      </symbol>
      <symbol id="i-pip" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M20.6 9.8V6.8a2.5 2.5 0 0 0-2.5-2.5h-13a2.5 2.5 0 0 0-2.5 2.5v10a2.5 2.5 0 0 0 2.5 2.5h4" />
        <rect x="12.1" y="12.3" width="8.5" height="7" rx="1.5" />
      </symbol>
      <symbol id="i-volume" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3.5 9.2H7l4.5-3.7v13L7 14.8H3.5z" />
        <path d="M15 9.1a4.2 4.2 0 0 1 0 5.8M17.8 6.4a7.8 7.8 0 0 1 0 11.2" />
      </symbol>
      <symbol id="i-volume-mute" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4.1 9.2h3.5l4.5-3.7v13L7.6 14.8H4.1z" />
        <path d="m15.6 9.2 5.2 5.6M20.8 9.2l-5.2 5.6" />
      </symbol>
      <symbol id="i-shuffle" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M3.1 7.5h3.5l6.4 9h5.6M3.1 16.5h3.5l6.4-9h5.6" />
        <path d="M16.2 4.9 18.8 7.5l-2.6 2.6M16.2 13.9l2.6 2.6-2.6 2.6" />
      </symbol>
      <symbol id="i-repeat" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4.5 10.6V8.8a2.5 2.5 0 0 1 2.5-2.5h12.5" />
        <path d="M16.9 3.7 19.5 6.3l-2.6 2.6" />
        <path d="M19.5 13.4v1.8a2.5 2.5 0 0 1-2.5 2.5H4.5" />
        <path d="M7.1 20.3 4.5 17.7l2.6-2.6" />
      </symbol>
      <symbol id="i-repeat-1" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M4.5 10.6V8.8a2.5 2.5 0 0 1 2.5-2.5h12.5" />
        <path d="M16.9 3.7 19.5 6.3l-2.6 2.6" />
        <path d="M19.5 13.4v1.8a2.5 2.5 0 0 1-2.5 2.5H4.5" />
        <path d="M7.1 20.3 4.5 17.7l2.6-2.6" />
        <path d="M10.9 10.7 12.3 9.5v5" stroke-width="1.9" />
      </symbol>
      <symbol id="i-check" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M5 11.6l4.4 4.4L19 6.6" />
      </symbol>
      <symbol id="i-link" viewBox="0 0 24 24" stroke-width="1.75">
        <path d="M10.3 13.7a3.6 3.6 0 0 0 5.1 0l3.3-3.3a3.6 3.6 0 0 0-5.1-5.1l-1.2 1.2" />
        <path d="M13.7 10.3a3.6 3.6 0 0 0-5.1 0l-3.3 3.3a3.6 3.6 0 0 0 5.1 5.1l1.2-1.2" />
      </symbol>
      <symbol id="i-up" viewBox="0 0 24 24">
        <path d="M12 19.5V4.5M5.5 11 12 4.5l6.5 6.5" />
      </symbol>
      <symbol id="i-pin" viewBox="0 0 24 24">
        <path d="M12 14.5V21M8.5 3h7M9.5 3v6l-3 3v2.5h11V12l-3-3V3" />
      </symbol>
      <symbol id="i-pencil" viewBox="0 0 24 24">
        <path d="M4 20l1-4.6L16.4 4a1.8 1.8 0 0 1 2.6 0l1 1a1.8 1.8 0 0 1 0 2.6L8.6 19z" />
        <path d="M14 6.5 17.5 10" />
      </symbol>
      <symbol id="i-eye" viewBox="0 0 24 24">
        <path d="M2.5 12S6 5.8 12 5.8 21.5 12 21.5 12 18 18.2 12 18.2 2.5 12 2.5 12z" />
        <circle cx="12" cy="12" r="2.6" />
      </symbol>
      <symbol id="i-folder-add" viewBox="0 0 24 24">
        <path d="M3 6.5a2 2 0 0 1 2-2h5.2l2 2H19a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
        <path d="M12 10v6M9 13h6" />
      </symbol>
    </svg>
  `;
}

export function Icon({ name }) {
  return html`<svg aria-hidden="true"><use href=${`#i-${name}`} /></svg>`;
}
