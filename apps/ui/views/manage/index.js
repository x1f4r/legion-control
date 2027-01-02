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

export function ManageScreen({ action, item = null, ...props }) {
  const Screen = SCREENS[action];
  return Screen ? html`<${Screen} key=${`${action}:${item || ''}`} item=${item} ...${props} />` : null;
}
