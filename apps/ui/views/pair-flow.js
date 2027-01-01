// Pairing this device with a machine: the one flow that first run and Settings both show.
// Run a command there, scan or paste its invite here, done.

import { html, useEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import {
  cleanInvite,
  createPairingController,
  describePairFailure,
  isNotAnInvite,
} from '../lib/pairing.js';
import { CopyButton, Notice } from './common.js';

function isTechnical() {
  return document.documentElement?.dataset?.technical === 'true';
}

/** The App's pairing controller and its state, or one of this screen's own when App gave none. */
export function usePairing({ link, pairingController = null, pairingState = null, home, onConnected }) {
  const own = useMemo(
    () =>
      pairingController
        ? null
        : createPairingController({
            link,
            onPaired: ({ next }) => {
              window.location.hash = home;
              onConnected?.(next);
            },
          }),
    [pairingController, link, home, onConnected],
  );
  const ctrl = pairingController || own;
  const [ownState, setOwnState] = useState(() => ctrl.getState());
  useEffect(() => {
    if (pairingController) return undefined;
    setOwnState(ctrl.getState());
    return ctrl.subscribe(setOwnState);
  }, [pairingController, ctrl]);
  return { ctrl, state: pairingState || ownState };
}

/** A command to run on a machine, with its copy button. */
export function CommandLine({ text }) {
  return html`
    <div class="command-line">
      <code>${text}</code>
      <${CopyButton} text=${text} label="Copy command" iconOnly=${true} />
    </div>
  `;
}

function PairingProgress({ node, cancelling, onCancel }) {
  const title = cancelling
    ? `Checking ${node || 'the machine'}…`
    : node
      ? `Pairing with ${node}…`
      : 'Pairing…';
  return html`
    <div class="pair-wait" role="status" aria-live="polite">
      <span class="pull-spinner" aria-hidden="true"></span>
      <strong>${title}</strong>
      <p>${cancelling ? 'It may have finished just now.' : 'This can take up to 45 seconds.'}</p>
      <button type="button" class="btn" disabled=${cancelling} aria-busy=${cancelling ? 'true' : undefined} onClick=${onCancel}>
        Cancel
      </button>
    </div>
  `;
}

/**
 * `screen` is where pairing was started from ('start' or 'settings'), `footer` what belongs between
 * the form and its buttons.
 */
export function PairFlow({ link, linkState, ctrl, state, screen, footer = null }) {
  const canScan = linkState?.can_scan !== false;
  const [pasteOpen, setPasteOpen] = useState(!canScan);
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState(null);
  const inviteRef = useRef(null);
  const outcomeRef = useRef(null);
  const askedForPaste = useRef(false);

  const { invite, deviceName, node, notice, source } = state;
  // What the camera read is not in the field, so the field's button must not send it.
  const typed = source === 'scan' ? '' : invite;
  const wrongText = pasteOpen && isNotAnInvite(typed);

  useEffect(() => {
    if (typeof link.deviceName !== 'function') return undefined;
    let alive = true;
    link
      .deviceName()
      .then((name) => {
        if (alive && name && !ctrl.getState().deviceName) ctrl.setDeviceName(name);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [link, ctrl]);

  useEffect(() => {
    if (!pasteOpen || !askedForPaste.current) return;
    askedForPaste.current = false;
    inviteRef.current?.focus();
    inviteRef.current?.scrollIntoView({ block: 'nearest', behavior: 'auto' });
  }, [pasteOpen]);

  const error = state.error || scanError;
  useEffect(() => {
    if (error || notice) outcomeRef.current?.scrollIntoView({ block: 'nearest', behavior: 'auto' });
  }, [error, notice]);

  function openPaste() {
    askedForPaste.current = true;
    setScanError(null);
    setPasteOpen(true);
  }

  function pair(text, from) {
    return ctrl.startPair({
      invite: cleanInvite(text),
      deviceName: ctrl.getState().deviceName,
      source: from,
      screen,
    });
  }

  async function onScan() {
    setScanError(null);
    ctrl.clearOutcome();
    setScanning(true);
    try {
      const scanned = await link.scanInvite();
      if (!scanned) return;
      if (!canScan) {
        // An invite from a picture names its machine before it is used.
        ctrl.setInvite(scanned);
        return;
      }
      setScanning(false);
      await pair(scanned, 'scan');
    } catch (err) {
      if (err?.code === 'cancelled') return;
      setScanError(err);
      // Without a camera the way on is the paste field, so it is already there.
      if (canScan && describePairFailure(err, { scanning: true })) setPasteOpen(true);
    } finally {
      setScanning(false);
    }
  }

  async function onSubmit(e) {
    e.preventDefault();
    if (!canSend) return;
    setScanError(null);
    await pair(typed, 'paste');
  }

  if (state.inFlight) {
    return html`
      <${PairingProgress}
        node=${node}
        cancelling=${state.cancelling}
        onCancel=${() => ctrl.cancelPair()}
      />
    `;
  }

  const words = describePairFailure(error, { node, scanning: !state.error && Boolean(scanError) });
  // An invite that can never work is not offered again until the text is another one.
  const canSend = Boolean(typed.trim()) && !wrongText && !(state.error && words && !words.retry);
  const canRestore = Boolean(notice?.restorable && invite && typeof ctrl.restorePair === 'function');
  const canRetry = Boolean(
    invite && !canRestore && (notice?.retryable || (state.error && (!words || words.retry))),
  );

  const scanButton = (primary) => html`
    <button
      type="button"
      class=${primary ? 'btn primary' : 'btn'}
      disabled=${scanning}
      onClick=${onScan}
    >
      ${canScan ? 'Scan the code' : 'Open QR image'}
    </button>
  `;

  // One primary button: what moves pairing on from where it stands.
  let primary;
  let other = null;
  if (canRestore) {
    primary = html`<button type="button" class="btn primary" onClick=${() => ctrl.restorePair()}>Restore pairing</button>`;
    other = scanButton(false);
  } else if (canRetry) {
    primary = html`<button type="button" class="btn primary" onClick=${() => ctrl.retryPair()}>Try again</button>`;
    other = scanButton(false);
  } else if (pasteOpen) {
    primary = html`
      <button
        type="submit"
        form="pair-form"
        class="btn primary"
        disabled=${!canSend}
      >
        ${node && canSend ? `Pair with ${node}` : 'Pair device'}
      </button>
    `;
    other = scanButton(false);
  } else {
    primary = scanButton(true);
    other = html`<button type="button" class="btn" onClick=${openPaste}>Paste invite</button>`;
  }

  return html`
    <div class="pair">
      <ol class="steps">
        <li>
          <p>On a machine with Legion, run</p>
          <${CommandLine} text="legion pair" />
          <p class="steps-or">
            Or on a device that is already paired: Settings, Connections, Let a device in.
          </p>
        </li>
        <li>
          <p>${canScan && !pasteOpen ? 'Scan the code it shows' : 'Paste the line it prints'}</p>
          ${pasteOpen
            ? html`
                <form id="pair-form" onSubmit=${onSubmit}>
                  <label class="field">
                    <span class="sr">Invite</span>
                    <textarea
                      ref=${inviteRef}
                      value=${typed}
                      onInput=${(e) => ctrl.setInvite(e.target.value)}
                      placeholder="legion-invite-…"
                      autocomplete="off"
                      autocapitalize="off"
                      spellcheck="false"
                      aria-invalid=${wrongText ? 'true' : undefined}
                    ></textarea>
                    ${wrongText
                      ? html`<small class="field-err" role="status">An invite starts with legion-invite.</small>`
                      : null}
                  </label>
                </form>
              `
            : null}
        </li>
      </ol>

      <label class="field pair-name">
        <span>Name this device</span>
        <input
          type="text"
          value=${deviceName}
          onInput=${(e) => ctrl.setDeviceName(e.target.value)}
          placeholder=${canScan ? 'phone' : 'computer'}
          autocomplete="off"
        />
      </label>

      <div ref=${outcomeRef} class="pair-outcome">
        ${notice
          ? html`
              <div class=${notice.kind === 'neutral' ? 'notice neutral' : 'notice'} role="status">
                <strong>${notice.title}</strong>
              </div>
            `
          : null}
        ${error
          ? words && !isTechnical()
            ? // Words of our own, which are not to be searched for commands to hide.
              html`<${Notice} title=${words.title} hint=${words.hint} technical=${true} />`
            : html`<${Notice} error=${error} />`
          : null}
      </div>

      ${footer}

      <div class="pair-actions">${primary}${other}</div>
    </div>
  `;
}
