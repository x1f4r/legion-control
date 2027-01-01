import { html, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { DOUBLE_TAP_STEPS, formatSpeed, PLAYBACK_SPEEDS } from '../lib/player.js';
import { Sheet } from './common.js';

const titles = {
  settings: 'Playback',
  speed: 'Speed',
  captions: 'Captions',
  sleep: 'Sleep timer',
  skip: 'Double-tap to seek',
  guide: 'Shortcuts',
};

const SLEEP_MINUTES = [5, 10, 15, 30, 45, 60];

function has(query) {
  return typeof window.matchMedia === 'function' && window.matchMedia(query).matches;
}

// Everything the keyboard and the fingers can do, one line each, for what this device has.
function shortcuts(skip) {
  const keys = [
    ['Space or K', 'Play or pause'],
    ['J and L', 'Skip 10 seconds'],
    ['0 to 9', 'Jump to 0 to 90%'],
    ['< and >', 'Slower, faster'],
    ['F', 'Full screen'],
    ['Z', 'Zoom to fill'],
    ['M', 'Mute'],
    ['N and P', 'Next, previous'],
  ];
  const touches = [
    ['Double-tap a side', `Skip ${skip} seconds`],
    ['Hold', 'Play at 2×'],
    ['Drag sideways', 'Seek, higher up is finer'],
    ['Pinch in full screen', 'Zoom to fill'],
  ];
  const pointer = has('(any-hover: hover)');
  const finger = has('(any-pointer: coarse)');
  return [
    ...(finger || !pointer ? touches : []),
    ...(pointer || !finger ? keys : []),
    ['Tap the time', 'Time left or length'],
  ];
}

function Setting({ label, value, checked, more = false, className = '', onClick }) {
  const toggle = typeof checked === 'boolean';
  return html`
    <button type="button" class=${`video-setting ${className}`} onClick=${onClick}
      role=${toggle ? 'switch' : undefined} aria-checked=${toggle ? String(checked) : undefined}>
      <span>${label}</span>
      ${value ? html`<span class="video-setting-value">${value}</span>` : null}
      ${toggle ? html`<span class="video-switch" aria-hidden="true"></span>` : null}
      ${more ? html`<${Icon} name="back" />` : null}
    </button>
  `;
}

// One of several: the chosen one is filled.
function Choices({ items, onPick }) {
  return html`
    <div class="video-choices">
      ${items.map(([value, label, chosen]) => html`
        <button type="button" key=${value} aria-pressed=${String(chosen)} onClick=${() => onPick(value)}>${label}</button>
      `)}
    </div>
  `;
}

export function VideoSettings({
  page, open, onClose, prefs, update, applyRate, loop, setLoop, sleep, setSleep, dims, tracks,
  pipMode, onTogglePip,
}) {
  const content = useRef(null);
  // Android Back calls WebView.goBack(). Give the entire settings sheet a single
  // history entry above the viewer (and above full screen, when active).
  useLayoutEffect(() => {
    const initialHash = location.hash;
    try {
      history.pushState({ legionPlaybackSettings: true }, '');
    } catch {
      return; // Embedded views can disallow pushState. Escape and Close still work.
    }
    const back = () => onClose();
    window.addEventListener('popstate', back);
    return () => {
      window.removeEventListener('popstate', back);
      if (!history.state?.legionPlaybackSettings) return;
      // Autoplay or media keys can replace the active video while the sheet
      // is open. Carry that change down to the viewer entry before routing.
      const hash = location.hash;
      if (hash !== initialHash) {
        window.addEventListener('popstate', () => {
          if (location.hash === initialHash) history.replaceState(history.state, '', hash);
        }, { capture: true, once: true });
      }
      history.back();
    };
  }, []);

  // Keep the focus inside the sheet as the list changes. The player restores focus on close.
  useLayoutEffect(() => {
    const sheet = content.current.closest('.sheet');
    sheet.scrollTop = 0;
    sheet.focus({ preventScroll: true });
  }, [page]);

  const sleepLabel = sleep ? new Date(sleep).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : 'Off';
  const captions = tracks.map((t, i) => [i, t.label || t.language || `Track ${i + 1}`, t.mode === 'showing']);
  const shownCaptions = captions.find(([, , showing]) => showing);
  return html`
    <${Sheet} title=${titles[page]} className=${page === 'settings' ? 'video-settings' : 'video-settings subpage'} entry=${false} onClose=${onClose}>
      <div ref=${content}>
        ${page !== 'settings' && html`
          <button type="button" class="btn icon video-settings-close back" aria-label="Back to playback settings"
            onClick=${() => open('settings')}><${Icon} name="back" /></button>
        `}
        <button type="button" class="btn icon video-settings-close" aria-label="Close playback settings" onClick=${onClose}>
          <${Icon} name="close" />
        </button>
        ${page === 'settings' && html`
          <${Setting} label="Speed" value=${formatSpeed(prefs.speed)} more onClick=${() => open('speed')} />
          ${tracks.length > 0 && html`
            <${Setting} label="Captions" value=${shownCaptions ? shownCaptions[1] : 'Off'} more onClick=${() => open('captions')} />
          `}
          <${Setting} label="Sleep timer" value=${sleepLabel} more onClick=${() => open('sleep')} />
          <${Setting} label="Double-tap to seek" value=${`${prefs.skip} seconds`} more onClick=${() => open('skip')} />
          <${Setting} label="Loop video" checked=${loop} onClick=${() => setLoop(!loop)} />
          <${Setting} label="Autoplay next video" checked=${prefs.autoplay}
            onClick=${() => {
              if (!prefs.autoplay) setLoop(false);
              update({ autoplay: !prefs.autoplay });
            }} />
          ${pipMode && html`<${Setting} className="player-pip-btn" label="Picture in picture" onClick=${onTogglePip} />`}
          <${Setting} label="Shortcuts" more onClick=${() => open('guide')} />
          ${dims.width > 0 && html`
            <div class="video-setting video-source">
              <span>Quality</span>
              <span class="video-setting-value">Original, ${dims.width} × ${dims.height}</span>
            </div>
          `}
        `}
        ${page === 'speed' && html`
          <div class="video-rate">
            <output>${formatSpeed(prefs.speed)}</output>
            <input type="range" min="0.25" max="2" step="0.05" value=${prefs.speed}
              ref=${(el) => el?.style.setProperty('--v', `${((prefs.speed - 0.25) / 1.75) * 100}%`)}
              aria-label="Fine playback speed" aria-valuetext=${formatSpeed(prefs.speed)}
              onInput=${(e) => applyRate(Number(e.currentTarget.value))} />
          </div>
          <div class="player-speed-menu">
            ${[0.25, ...PLAYBACK_SPEEDS].map((rate) => html`
              <button type="button" key=${rate} aria-pressed=${String(rate === prefs.speed)}
                onClick=${() => { applyRate(rate); onClose(); }}>${formatSpeed(rate)}</button>
            `)}
          </div>
        `}
        ${page === 'captions' && html`
          <${Choices} items=${[[-1, 'Off', !shownCaptions], ...captions]}
            onPick=${(chosen) => {
              tracks.forEach((t, i) => { t.mode = i === chosen ? 'showing' : 'disabled'; });
              onClose();
            }} />
        `}
        ${page === 'skip' && html`
          <${Choices} items=${DOUBLE_TAP_STEPS.map((n) => [n, `${n} seconds`, n === prefs.skip])}
            onPick=${(n) => { update({ skip: n }); onClose(); }} />
        `}
        ${page === 'sleep' && html`
          ${sleep && html`<p class="video-note">Pauses at ${sleepLabel}</p>`}
          <${Choices} items=${[[0, 'Off', !sleep], ...SLEEP_MINUTES.map((n) => [n, `${n} minutes`, false])]}
            onPick=${(n) => { setSleep(n ? Date.now() + n * 60000 : null); onClose(); }} />
        `}
        ${page === 'guide' && html`
          <dl class="video-guide">
            ${shortcuts(prefs.skip).map(([how, what]) => html`<div key=${how}><dt>${how}</dt><dd>${what}</dd></div>`)}
          </dl>
        `}
      </div>
    <//>
  `;
}
