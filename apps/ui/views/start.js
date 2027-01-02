// First run: pair this device with a machine (the apps), or give this browser a token. It also
// opens when the saved pairings could not be read, and over the app to pair again.

import { html, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { READ_MS, within } from '../lib/errors.js';
import { shortName } from '../lib/format.js';
import { Notice } from './common.js';
import { CommandLine, PairFlow, usePairing } from './pair-flow.js';

/** The page every first-run screen shares: one title, one column, its button within reach. */
function StartPage({ title, lede = null, onBack = null, children }) {
  return html`
    <div class="app standalone start">
      ${onBack
        ? html`
            <header class="top sub">
              <button type="button" class="btn icon back" aria-label="Back" onClick=${onBack}>
                <${Icon} name="back" />
              </button>
              <h1 class="start-heading">${title}</h1>
            </header>
          `
        : null}
      <main class="main">
        <div class="start-column">
          ${onBack
            ? null
            : html`
                <img class="start-mark" width="44" height="44" src="/icons/legion.svg" alt="Legion" />
                <h1 class="start-heading">${title}</h1>
              `}
          ${lede ? html`<p class="start-lede">${lede}</p>` : null}
          ${children}
        </div>
      </main>
    </div>
  `;
}

export function StartView({
  link,
  linkState,
  onConnected,
  onCancel,
  pairingController = null,
  pairingState = null,
}) {
  const [archived, setArchived] = useState(null);
  const pairing = usePairing({
    link,
    pairingController,
    pairingState,
    home: '#/machines',
    onConnected,
  });

  if (linkState?.needs === 'repair') {
    return html`
      <${RepairScreen}
        link=${link}
        repair=${linkState.repair || {}}
        onRepaired=${(info) => {
          setArchived(info);
          if (info.nextState && !info.nextState.ready) onConnected(info.nextState);
        }}
      />
    `;
  }

  if (archived?.nextState?.ready) {
    return html`
      <${StartPage} title="The damaged file is set aside">
        <${ArchivedNote} archivedTo=${archived.archivedTo} />
        <div class="pair-actions">
          <button
            type="button"
            class="btn primary"
            onClick=${() => {
              const next = archived.nextState;
              setArchived(null);
              onConnected(next);
            }}
          >
            Continue
          </button>
        </div>
      <//>
    `;
  }

  if (linkState?.needs === 'pairing' || link.kind === 'app') {
    const noLocalNode = linkState?.can_scan === false && !onCancel && !linkState?.ready;
    return html`
      <${StartPage}
        title="Pair this device"
        lede=${noLocalNode
          ? 'This computer does not run Legion as a machine, so it connects to one that does.'
          : 'Connect it to a machine you trust.'}
        onBack=${onCancel}
      >
        ${archived?.archivedTo ? html`<${ArchivedNote} archivedTo=${archived.archivedTo} />` : null}
        <${PairFlow}
          link=${link}
          linkState=${linkState}
          ctrl=${pairing.ctrl}
          state=${pairing.state}
          screen="start"
          footer=${html`<${PairingAccess} />`}
        />
      <//>
    `;
  }

  return html`<${TokenScreen} link=${link} linkState=${linkState} onConnected=${onConnected} />`;
}

/** What pairing gives away, in one line, and the rest for whoever asks. */
export function PairingAccess() {
  return html`
    <details class="access-note">
      <summary>The invite decides what this device may do.</summary>
      <p>
        This device gets a key of its own. It can also reach the other machines that share their
        device list with the one you pair. Anyone who manages that machine can remove this device at
        any time, under Settings, Connections.
      </p>
    </details>
  `;
}

function ArchivedNote({ archivedTo }) {
  return html`
    <div class="notice" role="status">
      <strong>The damaged file is kept</strong>
      <span class="start-path"><code>${archivedTo}</code></span>
      <span>
        Machines that were paired with this device still list it. Remove the old entry there, under
        Settings, Connections.
      </span>
    </div>
  `;
}

function RepairScreen({ link, repair, onRepaired }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);

  async function onRepair() {
    setError(null);
    setBusy(true);
    try {
      const res = await link.repairStore();
      onRepaired({ archivedTo: res?.archived_to || '', nextState: res?.state || null });
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  return html`
    <${StartPage}
      title="Saved pairings can't be read"
      lede="Legion stopped before changing anything, so this device's key and pairings are still in the file."
    >
      <div class="notice bad" role="status">
        <strong>${repair.message || 'The file is damaged or from a newer version.'}</strong>
        ${repair.path ? html`<span class="start-path"><code>${repair.path}</code></span>` : null}
      </div>
      <p class="start-lede">
        Starting fresh keeps the file as a backup. You then pair this device again, and machines it
        was paired with list the old entry until you remove it there.
      </p>
      ${error ? html`<${Notice} error=${error} />` : null}
      <div class="pair-actions">
        <button type="button" class="btn primary" disabled=${busy} aria-busy=${busy ? 'true' : undefined} onClick=${onRepair}>
          Set the file aside and start fresh
        </button>
      </div>
    <//>
  `;
}

function TokenScreen({ link, linkState, onConnected }) {
  const [token, setToken] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(linkState?.error || null);
  const node = linkState?.health?.node || 'this machine';

  async function onSubmit(e) {
    e.preventDefault();
    if (!token.trim()) return;
    setError(null);
    setBusy(true);
    try {
      const next = await within(READ_MS, node, () => link.setToken(token));
      setToken('');
      window.location.hash = '#/machines';
      onConnected(next);
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  return html`
    <${StartPage} title=${`Connect to ${shortName(node)}`} lede="This browser needs a token from it.">
      <form class="pair" onSubmit=${onSubmit}>
        <ol class="steps">
          <li>
            <p>On ${shortName(node)}, run</p>
            <${CommandLine} text="legion token.add phone phone" />
          </li>
          <li>
            <p>Paste the token it prints</p>
            <input
              class="input start-token"
              type="password"
              aria-label="Token"
              autocomplete="off"
              autocapitalize="off"
              spellcheck="false"
              value=${token}
              readonly=${busy}
              onInput=${(e) => {
                setToken(e.target.value);
                setError(null);
              }}
              placeholder="lgn_…"
            />
          </li>
        </ol>
        <div class="pair-outcome">${error ? html`<${Notice} error=${error} />` : null}</div>
        <details class="access-note">
          <summary>The token's role decides what this browser may do.</summary>
          <p>
            In the command, the first word names the token and the second says who it acts as.
            ${shortName(node)} keeps a record of what is done with it. Removing the token there locks this
            browser out at once.
          </p>
        </details>
        <div class="pair-actions">
          <button type="submit" class="btn primary" disabled=${busy || !token.trim()} aria-busy=${busy ? 'true' : undefined}>
            Connect
          </button>
        </div>
      </form>
    <//>
  `;
}
