// The screens for looking after Legion itself. Each one belongs to the action of the same name in
// lib/actions.js and opens at #/actions/<id>, or at #/actions/<id>/<machine> for one machine.

import { html } from '../../vendor/preact-htm.js';
import { AddMachineScreen } from './add-machine.js';
import { AgentsScreen } from './agents.js';
import { CheckupScreen } from './checkup.js';
import { CustomToolsScreen } from './custom-tools.js';
import { HistoryScreen } from './history.js';
import { AddProjectScreen } from './projects.js';
import { SharedSettingsScreen } from './shared-settings.js';
import { TextSearchScreen } from './text-search.js';
import { TokensScreen } from './tokens.js';
import { VersionsScreen } from './versions.js';

const SCREENS = {
  checkup: CheckupScreen,
  update: VersionsScreen,
  'add-machine': AddMachineScreen,
  sync: SharedSettingsScreen,
  agents: AgentsScreen,
  tokens: TokensScreen,
  history: HistoryScreen,
  'custom-tools': CustomToolsScreen,
  'add-project': AddProjectScreen,
  'text-search': TextSearchScreen,
};

// These ask every machine for itself, so one that refuses does not close them for the others.
const EACH_FOR_ITSELF = new Set(['checkup', 'update', 'agents', 'tokens', 'history', 'custom-tools', 'text-search']);

/** Whether `action` (from findActionById) has a screen of its own and may be opened. */
export function hasManageScreen(action, machines = []) {
  if (!action || !SCREENS[action.id]) return false;
  return action.allowed || (EACH_FOR_ITSELF.has(action.id) && machines.filter((m) => m.reachable).length > 1);
}

export function ManageScreen({ action, item = null, ...props }) {
  const Screen = SCREENS[action];
  return Screen ? html`<${Screen} key=${`${action}:${item || ''}`} item=${item} ...${props} />` : null;
}
