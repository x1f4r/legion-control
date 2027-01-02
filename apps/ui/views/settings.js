// Settings: connections, appearance, the machine list and updates. On a phone they are one page to
// scroll, with only Connections behind a row; in a wide window they are a list and a pane.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { Choices, CopyButton, Notice } from './common.js';
import { Facts, ValueRow } from './connection-parts.js';
import { ConnectionsPage } from './connections.js';
import { FileNameSingle, PaneName } from './file-name.js';
import { say, sayLate } from './kept.js';
import { ManageScreen } from '../lazy.js';
import { SplitView } from './split-view.js';
import { shortName } from '../lib/format.js';
import { findActionById, hasManageScreen } from '../lib/actions.js';
import { FLEET_PAGES, PAGE_PARENTS, routeHref } from '../lib/route.js';
import {
  ACCENT_SWATCHES,
  describeRefreshing,
  isReservedNameConnection,
  PAGE_TITLES,
  settingsPageTitle,
} from '../lib/settings.js';
import { describeUpdateSummary, formatUpdateTechnicalRows } from '../lib/updates.js';

export const UI_VERSION = '0.2.2';

// ── Controls ─────────────────────────────────────────────────────────────────────────────────

/** A name with its choices beside it, or below it where they do not fit. */
function ChoiceRow({ name, options, value, onChange }) {
  return html`
    <div class="setting">
      <span class="title">${name}</span>
      <${Choices}
        className="seg"
        aria-label=${name}
        value=${value}
        onChange=${onChange}
        options=${options.map(([id, label]) => ({ value: id, label }))}
      />
    </div>
  `;
}

function SwitchRow({ name, checked, disabled = false, onChange }) {
  return html`
    <label class="row switch row-switch">
      <span class="title">${name}</span>
      <input type="checkbox" checked=${Boolean(checked)} disabled=${disabled} onChange=${(e) => onChange(e.target.checked)} />
    </label>
  `;
}

// ── Appearance and the machine list ──────────────────────────────────────────────────────────

function AppearanceSettings({ settings, onUpdateSettings }) {
  const accent = ACCENT_SWATCHES.find((s) => s.id === settings.accent) || ACCENT_SWATCHES[0];
  return html`
    <div class="list">
      <${ChoiceRow}
        name="Theme"
        value=${settings.theme}
        options=${[
          ['system', 'System'],
          ['light', 'Light'],
          ['dark', 'Dark'],
        ]}
        onChange=${(theme) => onUpdateSettings({ theme })}
      />
      <div class="setting">
        <span class="title">Accent <span class="dim">${accent.label}</span></span>
        <${Choices}
          className="swatches"
          aria-label="Accent colour"
          value=${accent.id}
          onChange=${(id) => onUpdateSettings({ accent: id })}
          options=${ACCENT_SWATCHES.map((sw) => ({ value: sw.id, class: `swatch ${sw.id}`, 'aria-label': sw.label }))}
        />
      </div>
      <${ChoiceRow}
        name="Text size"
        value=${settings.textSize}
        options=${[
          ['small', 'Small'],
          ['medium', 'Medium'],
          ['large', 'Large'],
        ]}
        onChange=${(textSize) => onUpdateSettings({ textSize })}
      />
      <${ChoiceRow}
        name="Spacing"
        value=${settings.density}
        options=${[
          ['roomy', 'Roomy'],
          ['compact', 'Compact'],
        ]}
        onChange=${(density) => onUpdateSettings({ density })}
      />
      <${SwitchRow}
        name="Technical details"
        checked=${settings.technical}
        onChange=${(technical) => onUpdateSettings({ technical })}
      />
    </div>
  `;
}

function MachineListSettings({ settings, onUpdateSettings }) {
  return html`
    <div class="list">
      <${ChoiceRow}
        name="Refresh"
        value=${settings.refreshSeconds}
        options=${[
          [15, '15 s'],
          [30, '30 s'],
          [60, '1 min'],
          [0, 'Manual'],
        ]}
        onChange=${(refreshSeconds) => onUpdateSettings({ refreshSeconds })}
      />
      <${SwitchRow}
        name="Show processor, memory and storage"
        checked=${settings.showMetrics}
        onChange=${(showMetrics) => onUpdateSettings({ showMetrics })}
      />
      <${SwitchRow}
        name="Show machines that are off"
        checked=${settings.showOffline}
        onChange=${(showOffline) => onUpdateSettings({ showOffline })}
      />
      <${SwitchRow}
        name="Keep checking machines that are off"
        checked=${settings.checkOffline}
        onChange=${(checkOffline) => onUpdateSettings({ checkOffline })}
      />
    </div>
  `;
}

/** The device keeps this one itself, as transfers go on without the interface. */
function TransferSettings({ link }) {
  const [waits, setWaits] = useState(null);
  const take = (settings) => setWaits(Boolean(settings?.wifi_only_large));
  useEffect(() => {
    link.transferSettings().then(take, () => {});
  }, [link]);
  return html`
    <div class="list">
      <${SwitchRow}
        name="Large transfers only on Wi-Fi"
        checked=${waits}
        disabled=${waits === null}
        onChange=${(on) => {
          setWaits(on);
          link.setTransferSettings({ wifi_only_large: on }).then(take, (err) => {
            setWaits(!on);
            say('This setting was not changed.', err);
          });
        }}
      />
    </div>
  `;
}

// ── Updates ──────────────────────────────────────────────────────────────────────────────────

function hasUpdater(link, updateState) {
  return Boolean(
    updateState || (link?.kind === 'app' && typeof link?.checkUpdates === 'function'),
  );
}

const DOING = {
  install: 'Installing the update',
  check: 'Looking for an update',
  auto: 'Changing automatic updates',
};

function UpdateSettings({
  link,
  nodeInfo,
  technical,
  updateState,
  onCheckUpdates,
  onInstallUpdate,
  onSetAutoUpdate,
  onDismissUpdateNotice,
  canUpdateNodes = false,
}) {
  const [busy, setBusy] = useState('');
  const [error, setError] = useState(null);
  const shown = useRef(true);
  useEffect(() => () => {
    shown.current = false;
  }, []);
  const updater = hasUpdater(link, updateState);
  const summary = describeUpdateSummary(updater ? updateState : null, {
    doorKind: updater ? 'app' : link?.kind || 'http',
    nodeName: nodeInfo?.node || '',
  });
  const version = updateState?.current?.version || UI_VERSION;
  const rolledBack = updateState?.rolled_back;

  async function run(what, work) {
    if (!work || busy) return;
    setBusy(what);
    setError(null);
    try {
      await work();
    } catch (err) {
      if (shown.current) setError(err);
      else sayLate(DOING[what], err);
    } finally {
      setBusy('');
    }
  }

  return html`
    <div class="list">
      ${error ? html`<${Notice} error=${error} />` : null}
      ${rolledBack
        ? html`
            <${Notice}
              title=${`Kept version ${version}`}
              hint=${rolledBack.reason ||
              `Version ${rolledBack.version} did not start cleanly, so Legion went back to the previous copy.`}
              kind="warn"
              onDismiss=${onDismissUpdateNotice}
            />
          `
        : null}

      <div class="setting update-state">
        <span class="body" role="status">
          <span class="title">${summary.line}</span>
          ${summary.detail ? html`<span class="sub wrap">${summary.detail}</span>` : null}
        </span>
        ${updater && (summary.canAction || summary.showCheck)
          ? html`
              <span class="setting-actions">
                ${summary.canAction && summary.actionLabel
                  ? html`
                      <button
                        type="button"
                        class="btn small primary"
                        disabled=${Boolean(busy)}
                        aria-busy=${busy === 'install' ? 'true' : undefined}
                        onClick=${() => run('install', onInstallUpdate)}
                      >
                        ${summary.actionLabel}
                      </button>
                    `
                  : null}
                ${summary.showCheck
                  ? html`
                      <button
                        type="button"
                        class="btn small"
                        disabled=${Boolean(busy)}
                        aria-busy=${busy === 'check' ? 'true' : undefined}
                        onClick=${() => run('check', onCheckUpdates)}
                      >
                        Check now
                      </button>
                    `
                  : null}
              </span>
            `
          : null}
      </div>

      ${summary.manualCommand
        ? html`
            <div class="command-line">
              <code>${summary.manualCommand}</code>
              <${CopyButton} text=${summary.manualCommand} label="Copy command" iconOnly=${true} />
            </div>
          `
        : null}
      ${summary.manualSha256
        ? html`<${Facts} rows=${[['SHA-256', summary.manualSha256, { mono: true }]]} />`
        : null}

      ${summary.showAutoSwitch && updater
        ? html`
            <${SwitchRow}
              name="Update automatically"
              checked=${updateState?.auto_update}
              disabled=${Boolean(busy)}
              onChange=${(on) => run('auto', onSetAutoUpdate && (() => onSetAutoUpdate(on)))}
            />
          `
        : null}
      ${canUpdateNodes ? html`<${ValueRow} href="#/settings/update" title="Update your machines" />` : null}
    </div>

    ${summary.notes
      ? html`
          <h3 class="label">What is new</h3>
          <p class="release-notes">${summary.notes}</p>
        `
      : null}

    <h3 class="label">Version</h3>
    <${Facts}
      rows=${[
        [updater ? 'This app' : 'Interface', version],
        [
          nodeInfo?.node ? html`<${FileNameSingle} name=${nodeInfo.node} lines=${2} />` : 'Connected machine',
          `${nodeInfo?.version || 'unknown'}${technical && nodeInfo?.build ? ` (${nodeInfo.build})` : ''}`,
        ],
        technical && ['Protocol', String(nodeInfo?.protocol ?? 1)],
        ...(technical && updater
          ? formatUpdateTechnicalRows(updateState).map((r) => [
              r.key.charAt(0).toUpperCase() + r.key.slice(1),
              r.value,
            ])
          : []),
      ]}
    />
  `;
}

// ── The shell ────────────────────────────────────────────────────────────────────────────────

/** The one thing worth saying about the connections before they are opened. */
function connectionsValue(linkState, link) {
  const nodes = linkState?.nodes || [];
  const review =
    nodes.some((n) => n.identity_changed || isReservedNameConnection(n)) ||
    (linkState?.disagreements || []).length > 0;
  if (review) return { value: 'Needs review', warn: true };
  if (link?.kind !== 'app') return { value: shortName(nodes[0]?.node), warn: false };
  return { value: nodes.length === 1 ? shortName(nodes[0].node) : '', warn: false };
}

function updatesValue(link, updateState) {
  const phase = updateState?.phase;
  if (!hasUpdater(link, updateState)) return UI_VERSION;
  if (['ready', 'available', 'manual', 'needs_permission'].includes(phase)) {
    const next = updateState?.available?.version;
    return next ? `${next} available` : 'Update available';
  }
  return updateState?.current?.version || UI_VERSION;
}

export function SettingsView(props) {
  const { route, wide, link, linkState, nodeInfo, settings, updateState, onUpdateSettings } = props;
  const technical = Boolean(settings?.technical);
  const asked = route.page === 'device' ? 'connections' : route.page;
  const page = asked || (wide ? 'connections' : null);
  const connections = connectionsValue(linkState, link);

  const fleetPages = FLEET_PAGES.filter((id) =>
    hasManageScreen(findActionById(id, props.tools, props.allowedSet, nodeInfo?.whoami), props.snapshot?.machines),
  );
  const indexPages = fleetPages.filter((id) => !PAGE_PARENTS[id]);
  const canUpdateNodes = hasManageScreen(
    findActionById('update', props.tools, props.allowedSet, nodeInfo?.whoami),
    props.snapshot?.machines,
  );

  function renderPage(which) {
    if (which === 'connections') {
      return html`
        <${ConnectionsPage}
          ...${props}
          technical=${technical}
        />
      `;
    }
    if (which === 'appearance') {
      return html`<${AppearanceSettings} settings=${settings} onUpdateSettings=${onUpdateSettings} />`;
    }
    if (which === 'refreshing') {
      return html`<${MachineListSettings} settings=${settings} onUpdateSettings=${onUpdateSettings} />`;
    }
    if (which === 'transfers') return link?.canWaitForWifi ? html`<${TransferSettings} link=${link} />` : null;
    if (which === 'about') {
      return html`
        <${UpdateSettings}
          link=${link}
          nodeInfo=${nodeInfo}
          technical=${technical}
          updateState=${updateState}
          onCheckUpdates=${props.onCheckUpdates}
          onInstallUpdate=${props.onInstallUpdate}
          onSetAutoUpdate=${props.onSetAutoUpdate}
          onDismissUpdateNotice=${props.onDismissUpdateNotice}
          canUpdateNodes=${canUpdateNodes}
        />
      `;
    }
    if (!FLEET_PAGES.includes(which)) return null;
    if (!fleetPages.includes(which)) {
      return html`<div class="empty">${nodeInfo?.node || 'This machine'} does not offer this here.</div>`;
    }
    return html`
      <${ManageScreen}
        action=${which}
        link=${link}
        capsStore=${props.capsStore}
        snapshot=${props.snapshot}
        nodeInfo=${nodeInfo}
        tools=${props.tools}
        allowedSet=${props.allowedSet}
        technical=${technical}
        onRequestConfirm=${props.onRequestConfirm}
        onRegisterRefresh=${props.onRegisterRefresh}
        onRefreshFleet=${props.onRefreshFleet}
        onEnsureAwake=${props.onEnsureAwake}
      />
    `;
  }

  const row = (which, value = '', warn = false) => html`
    <${ValueRow}
      href=${routeHref({ section: 'settings', page: which })}
      title=${PAGE_TITLES[which]}
      value=${value}
      warn=${warn}
      selected=${wide && (PAGE_PARENTS[page] || page) === which}
    />
  `;

  if (wide) {
    const title = settingsPageTitle({ ...route, page });
    return html`
      <${SplitView}
        leftTitle="Settings"
        leftBody=${html`
          <nav class="settings-index list" aria-label="Settings">
            ${row('connections', connections.value, connections.warn)} ${row('appearance')}
            ${row('refreshing', describeRefreshing(settings))}
            ${link?.canWaitForWifi ? row('transfers') : null}
            ${row('about', updatesValue(link, updateState))}
            ${fleetPages.length > 0
              ? html`<h2 class="label">All machines</h2>${indexPages.map((id) => row(id))}`
              : null}
          </nav>
        `}
        rightTitle=${page === 'connections' && route.sub
          ? html`
              <a
                class="btn icon split-back"
                href=${routeHref({ section: 'settings', page: 'connections' })}
                aria-label="Back to Connections"
              >
                <${Icon} name="back" />
              </a>
              <${PaneName} name=${title} />
            `
          : title}
        onRightRefresh=${props.onScreenRefresh}
        rightBody=${html`<div class="settings-pane" key=${page}>${renderPage(page)}</div>`}
      />
    `;
  }

  if (page) return html`<div class="settings-pane">${renderPage(page)}</div>`;

  return html`
    <div class="settings-all">
      <nav class="list" aria-label="Connections">
        ${row('connections', connections.value, connections.warn)}
      </nav>
      <section>
        <h2 class="label">Appearance</h2>
        ${renderPage('appearance')}
      </section>
      <section>
        <h2 class="label">Machine list</h2>
        ${renderPage('refreshing')}
      </section>
      ${link?.canWaitForWifi
        ? html`
            <section>
              <h2 class="label">Transfers</h2>
              ${renderPage('transfers')}
            </section>
          `
        : null}
      <section>
        <h2 class="label">Updates</h2>
        ${renderPage('about')}
      </section>
      ${fleetPages.length > 0
        ? html`
            <section>
              <h2 class="label">All machines</h2>
              <nav class="list" aria-label="All machines">${indexPages.map((id) => row(id))}</nav>
            </section>
          `
        : null}
    </div>
  `;
}
