import { html, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { DOUBLE_TAP_STEPS, formatSpeed, PLAYBACK_SPEEDS } from '../lib/player.js';
import { Sheet } from './common.js';

const titles = {
  settings: 'Playback settings',
  speed: 'Playback speed',
  skip: 'Double-tap to seek',
  sleep: 'Sleep timer',
  guide: 'Playback shortcuts',
};

function Setting({ icon, label, value, checked, onClick }) {
  const toggle = typeof checked === 'boolean';
  return html`
    <button type="button" class="video-setting" onClick=${onClick}
      role=${toggle ? 'switch' : undefined} aria-checked=${toggle ? String(checked) : undefined}>
      <${Icon} name=${icon} />
      <span>${label}</span>
      ${toggle
        ? html`<span class="video-switch" aria-hidden="true"></span>`
        : html`<span class="video-setting-value">${value}</span><${Icon} name="back" />`}
    </button>
  `;
}

export function VideoSettings({
  page, open, onClose, prefs, update, applyRate, loop, setLoop, sleep, setSleep, dims, tracks,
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

  // Keep the focus inside the sheet as the list changes. The player restores the trigger on close.
  useLayoutEffect(() => {
    const sheet = content.current.closest('.sheet');
    sheet.scrollTop = 0;
    sheet.focus({ preventScroll: true });
    function cycle(e) {
      if (e.key !== 'Tab') return;
      const controls = sheet.querySelectorAll('button, input, select');
      const first = controls[0];
      const last = controls[controls.length - 1];
      if (e.shiftKey && (e.target === first || e.target === sheet)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && e.target === last) {
        e.preventDefault();
        first.focus();
      }
    }
    sheet.addEventListener('keydown', cycle);
    return () => sheet.removeEventListener('keydown', cycle);
  }, [page]);

  const sleepLabel = sleep ? new Date(sleep).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : 'Off';
  const skip = page === 'skip';
  return html`
    <${Sheet} title=${titles[page]} className=${page === 'settings' ? 'video-settings' : 'video-settings subpage'} onClose=${onClose}>
      <div ref=${content}>
        ${page !== 'settings' && html`
          <button type="button" class="btn icon video-settings-close back" aria-label="Back to playback settings"
            onClick=${() => open('settings')}><${Icon} name="back" /></button>
        `}
        <button type="button" class="btn icon video-settings-close" aria-label="Close playback settings" onClick=${onClose}>
          <${Icon} name="close" />
        </button>
        ${page === 'settings' && html`
          <div class="video-source">
            <${Icon} name="video" /> Original quality
            <span>${dims.width > 0 ? `${dims.width} × ${dims.height}` : ''}</span>
          </div>
          <${Setting} icon="speed" label="Playback speed" value=${formatSpeed(prefs.speed)} onClick=${() => open('speed')} />
          <${Setting} icon="fast-forward" label="Double-tap to seek" value=${`${prefs.skip} seconds`} onClick=${() => open('skip')} />
          <${Setting} icon="timer" label="Sleep timer" value=${sleepLabel} onClick=${() => open('sleep')} />
          ${tracks.length > 0 && html`
            <label class="video-setting">
              <${Icon} name="doc" /> Captions
              <select value=${String(tracks.findIndex((t) => t.mode === 'showing'))}
                onChange=${(e) => {
                  const active = Number(e.currentTarget.value);
                  tracks.forEach((t, i) => { t.mode = i === active ? 'showing' : 'disabled'; });
                }}>
                <option value="-1">Off</option>
                ${tracks.map((t, i) => html`<option value=${i}>${t.label || t.language || `Track ${i + 1}`}</option>`)}
              </select>
            </label>
          `}
          <div class="video-rule"></div>
          <${Setting} icon="repeat-1" label="Loop video" checked=${loop} onClick=${() => setLoop(!loop)} />
          <${Setting} icon="next" label="Autoplay next video" checked=${prefs.autoplay}
            onClick=${() => {
              if (!prefs.autoplay) setLoop(false);
              update({ autoplay: !prefs.autoplay });
            }} />
          <${Setting} icon="actions" label="Playback shortcuts" onClick=${() => open('guide')} />
        `}
        ${page === 'speed' && html`
          <div class="video-rate">
            <output>${formatSpeed(prefs.speed)}</output>
            <input type="range" min="0.25" max="2" step="0.05" value=${prefs.speed}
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
        ${(skip || page === 'sleep') && html`
          <div class="video-choices">
            ${(skip ? DOUBLE_TAP_STEPS : [5, 10, 15, 30, 45, 60]).map((n) => html`
              <button type="button" key=${n} aria-pressed=${skip ? String(n === prefs.skip) : undefined}
                onClick=${() => {
                  if (skip) update({ skip: n });
                  else setSleep(Date.now() + n * 60000);
                  onClose();
                }}>${n} ${skip ? 'seconds' : 'minutes'}</button>
            `)}
          </div>
          ${!skip && sleep && html`
            <button type="button" class="video-setting" onClick=${() => { setSleep(null); onClose(); }}>
              <${Icon} name="close" /> Cancel timer for ${sleepLabel}
            </button>
          `}
        `}
        ${page === 'guide' && html`
          <dl class="video-guide">
            <dt>Keyboard</dt><dd>J and L skip 10 seconds. K pauses or plays. 0–9 jump to 0–90%. Use ${'<'} and ${'>'} to change speed, F for full screen.</dd>
            <dt>Double-tap either side</dt><dd>Go back or forward ${prefs.skip} seconds. Keep tapping to skip farther.</dd>
            <dt>Hold while playing</dt><dd>Speed up to 2× until you let go.</dd>
            <dt>Drag across the picture</dt><dd>With controls visible, slide to seek. Move up for finer control.</dd>
            <dt>Pinch in full screen</dt><dd>Switch between the whole picture and a cropped view that fills the screen.</dd>
            <dt>Tap the time</dt><dd>Switch between time left and total duration.</dd>
          </dl>
        `}
      </div>
    <//>
  `;
}
