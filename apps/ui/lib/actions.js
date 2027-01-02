// What a person can do and where they can go: the actions behind `#/actions/<id>`, a machine's
// power choices, and the index "Jump to" searches.

import { machineRefused, machineStanding, STANDING_WORDS } from './activity.js';
import { machineDot } from './fleet.js';
import { osLabel } from './format.js';
import { FLEET_PAGES, routeHref } from './route.js';
import { unavailableReason } from './schema.js';

/**
 * `tab` opens a section of the chosen machine, `power` asks to confirm on the chosen machine, and
 * `form` fills in the tool's own arguments. `screen` has a screen of its own in views/manage.
 */
export const ACTION_DEFS = [
  { id: 'sleep', title: 'Sleep', tool: 'power.sleep', kind: 'power' },
  { id: 'wake', title: 'Wake', tool: 'power.wake', kind: 'wake' },
  { id: 'restart', title: 'Restart', tool: 'power.restart', kind: 'power' },
  { id: 'shutdown', title: 'Shut down', tool: 'power.shutdown', kind: 'power' },
  { id: 'browse', title: 'Files', tool: 'fs.list', kind: 'tab', tab: 'files' },
  { id: 'copy', title: 'Copy between machines', tool: 'fs.transfer', fallbackTools: ['fs.copy'], kind: 'form', aliases: 'move send transfer files' },
  { id: 'command', title: 'Run a command', tool: 'exec.run', kind: 'tab', tab: 'command' },
  { id: 'update', title: 'Update your machines', tool: 'meta.update', kind: 'screen', icon: 'download', home: true, aliases: 'legion upgrade version versions release' },
  { id: 'checkup', title: 'Check-up', tool: 'meta.doctor', kind: 'screen', icon: 'check', aliases: 'doctor health problems diagnose fix' },
  { id: 'text-search', title: 'Search in files', tool: 'fs.grep', kind: 'screen', icon: 'search', aliases: 'grep find text words inside' },
  { id: 'custom-tools', title: 'Your tools', tool: 'ext.list', kind: 'screen', icon: 'star', aliases: 'custom own commands scripts saved' },
  { id: 'add-project', title: 'Add a project', tool: 'proj.discover', kind: 'screen', icon: 'archive', aliases: 'git clone repository discover' },
  { id: 'sync', title: 'Shared settings', tool: 'fleet.sync', kind: 'screen', icon: 'sync', aliases: 'sync fleet config same' },
  { id: 'agents', title: 'AI agents', tool: 'agent.list', kind: 'screen', icon: 'send', aliases: 'mcp claude codex assistant access' },
  { id: 'tokens', title: 'Access tokens', tool: 'token.list', kind: 'screen', icon: 'link', aliases: 'token key sign in script api' },
  { id: 'history', title: 'History', tool: 'audit.tail', kind: 'screen', icon: 'timer', aliases: 'audit log who did what' },
  { id: 'projects', title: 'Projects', tool: 'proj.list', kind: 'tab', tab: 'projects' },
  { id: 'services', title: 'Services', tool: 'svc.list', kind: 'tab', tab: 'services' },
  { id: 'ping', title: 'Check machines', tool: 'fleet.ping', kind: 'form', aliases: 'ping refresh answer' },
  { id: 'add-machine', title: 'Add a machine', tool: 'fleet.add', kind: 'screen', icon: 'link', home: true, aliases: 'connect new computer ssh tailscale' },
];

export function plainDenyReason(toolSpec, whoami) {
  const effect = toolSpec?.effect;
  if (effect === 'admin') return 'Only an owner can do this';
  if (effect === 'power') return 'Power controls are not allowed on this device';
  if (effect === 'destroy') return 'Removing files is not allowed on this device';
  if (effect === 'exec') return 'Running commands is not allowed on this device';
  if (effect === 'write') return 'Making changes is not allowed on this device';
  const role = whoami?.role;
  return role ? `Not allowed for ${role}` : 'Not allowed on this device';
}

/** The actions the node's live tool catalogue has, each with whether this device may use it. */
export function resolveActions({ tools = [], allowedSet = null, whoami = null } = {}) {
  const specs = new Map();
  for (const t of tools || []) if (t?.name) specs.set(t.name, t);
  const out = [];
  for (const def of ACTION_DEFS) {
    const tool = [def.tool, ...(def.fallbackTools || [])].find((name) => specs.has(name)) || def.tool;
    const spec = specs.get(tool) || null;
    // An older node without the tool does not offer the action, once its catalogue is known.
    if (specs.size > 0 && !spec) continue;
    const allowed = allowedSet ? allowedSet.has(tool) : true;
    out.push({ ...def, tool, spec, allowed, reason: allowed ? null : plainDenyReason(spec, whoami) });
  }
  return out;
}

export function findActionById(id, tools = [], allowedSet = null, whoami = null) {
  return resolveActions({ tools, allowedSet, whoami }).find((item) => item.id === id) || null;
}

// These ask every machine for itself, so one that refuses does not close them for the others.
const EACH_FOR_ITSELF = new Set(['checkup', 'update', 'agents', 'tokens', 'history', 'custom-tools', 'text-search']);

/** Whether `action` (from findActionById) has a screen of its own and may be opened. */
export function hasManageScreen(action, machines = []) {
  if (action?.kind !== 'screen') return false;
  return action.allowed || (EACH_FOR_ITSELF.has(action.id) && machines.filter((m) => m.reachable).length > 1);
}

/**
 * What the power menu of `machine` offers: the verbs, which of them are refused and why, and what
 * the machine is already about to do.
 */
export function powerChoices(machine, { allowedSet = null, whoami = null, technical = false, wakePending = false } = {}) {
  const may = (tool) => (allowedSet ? allowedSet.has(tool) : true);
  const deny = (tool) =>
    technical
      ? unavailableReason({ name: tool, effect: 'power' }, whoami)
      : plainDenyReason({ name: tool, effect: 'power' }, whoami);
  const choice = (tool, label, args = {}) => ({
    key: `${tool}:${args.into || ''}`,
    tool,
    label,
    args,
    reason: may(tool) ? null : deny(tool),
  });

  if (!machine || machine.status === 'asking' || machine.asking || machine.unanswered) {
    return { state: 'asking', items: [], pending: null };
  }
  // It answered, so it is on, and it takes nothing from this device.
  if (machineRefused(machine)) return { state: 'refused', items: [], pending: null };
  if (!machine.reachable) {
    if (wakePending) return { state: 'waking', items: [], pending: null };
    const wake = choice('power.wake', 'Wake', { machine: machine.name });
    if (!machine.canWake) wake.reason = 'Waking is not set up for this machine';
    return { state: 'off', items: [wake], pending: null };
  }
  // One power action at a time: until it has happened, calling it off is the only choice left.
  const pending = machine.power?.pending || null;
  if (pending) return { state: 'on', items: [], pending, canCancel: may('power.cancel') };
  const targets = Array.isArray(machine.power?.targets) ? machine.power.targets : [];
  return {
    state: 'on',
    pending: null,
    items: [
      choice('power.sleep', 'Sleep'),
      choice('power.restart', 'Restart'),
      ...targets
        .filter((t) => t?.name)
        .map((t) => choice('power.restart', `Restart into ${osLabel(t.name)}`, { into: t.name })),
      choice('power.shutdown', 'Shut down'),
    ],
  };
}

const POWER_ALIASES = {
  'power.sleep': 'suspend power',
  'power.restart': 'reboot power',
  'power.shutdown': 'shutdown turn switch power off',
  'power.wake': 'turn switch power on start',
};

/**
 * Everything "Jump to" finds. `home` entries are listed before anything is typed; the rest appear
 * once the query names them. `allowedOnMachine(name)` are the tools this device may use there. An
 * entry has an `href` to open, a `power` choice to confirm, or a `run` name the caller carries out.
 */
export function jumpIndex({
  deviceNoun = 'device',
  machines = [],
  tools = [],
  allowedSet = null,
  allowedOnMachine = () => allowedSet,
  whoami = null,
  showOffline = true,
  technical = false,
  canPair = false,
  canWaitForWifi = false,
} = {}) {
  const out = [];
  const add = (entry) => out.push({ detail: '', aliases: '', home: false, ...entry });
  const go = (id, title, icon, route, rest = {}) => add({ id, title, icon, href: routeHref(route), ...rest });
  const actions = resolveActions({ tools, allowedSet, whoami });
  const action = (id) => actions.find((a) => a.id === id && a.allowed) || null;
  const offers = (machine, id) => {
    const tool = actions.find((a) => a.id === id)?.tool;
    return Boolean(tool) && (allowedOnMachine(machine.name)?.has(tool) ?? true);
  };
  const listed = machines.filter((m) => showOffline || m.reachable || m.asking || m.status === 'asking');

  for (const m of listed) {
    go(`m:${m.name}`, m.name, 'machines', { section: 'machines', machine: m.name }, {
      group: 'Machines',
      home: true,
      detail: m.reachable && !m.unanswered ? '' : STANDING_WORDS[machineStanding(m)],
      aliases: 'machine overview',
      dot: machineDot(m),
    });
  }

  go('files', 'Files', 'files', { section: 'files' }, { group: 'Places', home: true, aliases: 'copy move send transfer' });
  go('favourites', 'Favourites', 'star', { section: 'files', view: 'favourites' }, { group: 'Places', home: true, aliases: 'files starred pinned' });
  go('recent', 'Recent', 'timer', { section: 'files', view: 'recent' }, { group: 'Places', home: true, aliases: 'files opened' });
  go('activity', 'Activity', 'activity', { section: 'activity' }, { group: 'Places', home: true, aliases: 'jobs transfers running' });
  go('settings', 'Settings', 'gear', { section: 'settings' }, { group: 'Places', home: true, aliases: 'technical details preferences' });
  go('machines', 'Machines', 'machines', { section: 'machines' }, { group: 'Places', aliases: 'fleet home' });

  if (action('ping')) {
    add({ id: 'ping', title: 'Check machines', icon: 'refresh', run: 'check', group: 'Actions', home: true, aliases: action('ping').aliases });
  }
  // Files sends between machines. This is the tool with everything it can be told.
  if (technical && action('copy')) {
    go('copy', action('copy').title, 'copy', { section: 'actions', action: 'copy' }, { group: 'Actions', home: true, aliases: action('copy').aliases });
  }
  for (const a of actions) {
    if (!hasManageScreen(a, listed)) continue;
    go(a.id, a.title, a.icon, FLEET_PAGES.includes(a.id) ? { section: 'settings', page: a.id } : { section: 'actions', action: a.id }, { group: 'Actions', home: Boolean(a.home), aliases: a.aliases });
  }
  if (technical) {
    go('tools', 'All tools', 'actions', { section: 'actions', allTools: true }, { group: 'Actions', home: true });
  }

  for (const m of listed) {
    for (const c of powerChoices(m, { allowedSet: m.reachable ? allowedOnMachine(m.name) : allowedSet }).items) {
      if (c.reason) continue;
      add({
        id: `p:${m.name}:${c.key}`,
        title: c.args.into ? `Restart ${m.name} into ${osLabel(c.args.into)}` : `${c.label} ${m.name}`,
        icon: 'power',
        power: { machine: m.name, choice: c },
        aliases: POWER_ALIASES[c.tool],
      });
    }
    if (!m.reachable) continue;
    if (offers(m, 'browse')) go(`f:${m.name}`, `Files on ${m.name}`, 'files', { section: 'files', view: 'folder', machine: m.name }, { aliases: 'browse folders' });
    if (offers(m, 'command')) go(`c:${m.name}`, `Run a command on ${m.name}`, 'actions', { section: 'machines', machine: m.name, tab: 'command' }, { aliases: 'terminal shell' });
    if (offers(m, 'services')) go(`s:${m.name}`, `Services on ${m.name}`, 'gear', { section: 'machines', machine: m.name, tab: 'services' }, { aliases: 'daemon' });
    if (offers(m, 'projects')) go(`j:${m.name}`, `Projects on ${m.name}`, 'archive', { section: 'machines', machine: m.name, tab: 'projects' }, { aliases: 'git pull tasks' });
    go(`a:${m.name}`, `Activity on ${m.name}`, 'activity', { section: 'machines', machine: m.name, tab: 'activity' }, { aliases: 'jobs' });
  }

  const setting = (page, title, aliases) =>
    go(`set:${page}`, title, 'gear', { section: 'settings', page }, { detail: 'Settings', aliases });
  setting('connections', 'Connections', `this ${deviceNoun} paired devices pairing role permissions forget identity`);
  setting('appearance', 'Appearance', 'theme dark light accent colour color text size spacing');
  setting('refreshing', 'Machine list', 'refresh refreshing interval offline load bars');
  if (canWaitForWifi) setting('transfers', 'Transfers', 'large wi-fi wifi mobile data');
  setting('about', 'Updates', 'about version update release');
  if (canPair) go('pair', 'Pair a machine', 'link', { section: 'settings', page: 'connections', sub: 'pair' }, { detail: 'Settings', aliases: 'invite scan qr code' });
  if (tools.some((t) => t?.name === 'device.invite') && (!allowedSet || allowedSet.has('device.invite'))) {
    go('invite', 'Let a device in', 'link', { section: 'settings', page: 'connections', sub: 'invite' }, { detail: 'Settings', aliases: 'invite another qr code phone' });
  }
  if (technical) {
    for (const t of tools) {
      if (!t?.name || (allowedSet && !allowedSet.has(t.name))) continue;
      go(`t:${t.name}`, t.name, 'actions', { section: 'actions', allTools: true, tool: t.name }, { detail: 'Tool', mono: true });
    }
  }
  return out;
}

/** The entries a query names, best first: a title that starts with a word beats one that holds it. */
export function searchJump(index, query, limit = 60) {
  const terms = String(query || '').toLowerCase().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return index.filter((e) => e.home);
  const scored = [];
  index.forEach((entry, order) => {
    const title = entry.title.toLowerCase();
    const rest = `${entry.detail} ${entry.aliases}`.toLowerCase();
    let score = title === terms.join(' ') ? -1 : 0;
    for (const term of terms) {
      const at = title.indexOf(term);
      if (at === 0) continue;
      if (at > 0) score += /[\s._-]/.test(title[at - 1]) ? 1 : 2;
      else if (rest.includes(term)) score += 3;
      else return;
    }
    scored.push({ entry, order, score });
  });
  return scored
    .sort((a, b) => a.score - b.score || a.order - b.order)
    .slice(0, limit)
    .map((s) => s.entry);
}
