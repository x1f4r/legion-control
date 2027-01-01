// Persistent UI preferences: appearance, density, machine card options, technical mode, refreshing.

export const SETTINGS_KEY = 'legion.settings.v1';
const LEGACY_THEME_KEY = 'legion.theme';

/** The default comes first: graphite is the interface's own ink, the rest are a choice. */
export const ACCENT_SWATCHES = [
  { id: 'neutral', label: 'Graphite' },
  { id: 'green', label: 'Green' },
  { id: 'blue', label: 'Blue' },
  { id: 'violet', label: 'Violet' },
  { id: 'amber', label: 'Amber' },
  { id: 'rose', label: 'Rose' },
];

/**
 * Written beside the stored settings since graphite became the default accent. Before that, every
 * saved setting also saved `green`, so a green without this mark is the old default, not a choice.
 */
const LOOK_VERSION = 2;

const VALID_THEMES = new Set(['system', 'light', 'dark']);
const VALID_ACCENTS = new Set(ACCENT_SWATCHES.map((s) => s.id));
const VALID_TEXT_SIZES = new Set(['small', 'medium', 'large']);
const VALID_DENSITIES = new Set(['roomy', 'compact']);
const VALID_REFRESH = new Set([0, 15, 30, 60]);

export const DEFAULT_SETTINGS = Object.freeze({
  theme: 'system',
  accent: 'neutral',
  textSize: 'medium',
  density: 'roomy',
  showMetrics: true,
  showOffline: true,
  technical: false,
  refreshSeconds: 15,
  checkOffline: true,
});

export function normalizeSettings(raw) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const refreshNum = Number(src.refreshSeconds);
  return {
    theme: VALID_THEMES.has(src.theme) ? src.theme : DEFAULT_SETTINGS.theme,
    accent: VALID_ACCENTS.has(src.accent) ? src.accent : DEFAULT_SETTINGS.accent,
    textSize: VALID_TEXT_SIZES.has(src.textSize) ? src.textSize : DEFAULT_SETTINGS.textSize,
    density: VALID_DENSITIES.has(src.density) ? src.density : DEFAULT_SETTINGS.density,
    showMetrics:
      typeof src.showMetrics === 'boolean' ? src.showMetrics : DEFAULT_SETTINGS.showMetrics,
    showOffline:
      typeof src.showOffline === 'boolean' ? src.showOffline : DEFAULT_SETTINGS.showOffline,
    technical: typeof src.technical === 'boolean' ? src.technical : DEFAULT_SETTINGS.technical,
    refreshSeconds: VALID_REFRESH.has(refreshNum) ? refreshNum : DEFAULT_SETTINGS.refreshSeconds,
    checkOffline:
      typeof src.checkOffline === 'boolean' ? src.checkOffline : DEFAULT_SETTINGS.checkOffline,
  };
}

export function readSettings(storage) {
  if (!storage || typeof storage.getItem !== 'function') {
    return { ...DEFAULT_SETTINGS };
  }
  try {
    const raw = storage.getItem(SETTINGS_KEY);
    if (raw) {
      const stored = JSON.parse(raw);
      const oldDefaultAccent = stored?.accent === 'green' && !(stored?.look >= LOOK_VERSION);
      return normalizeSettings(oldDefaultAccent ? { ...stored, accent: undefined } : stored);
    }
    // Migrate legacy theme preference if no v1 settings exist yet.
    const legacyTheme = storage.getItem(LEGACY_THEME_KEY);
    if (VALID_THEMES.has(legacyTheme)) {
      return normalizeSettings({ theme: legacyTheme });
    }
  } catch {
    // Ignore corrupt or unavailable storage.
  }
  return { ...DEFAULT_SETTINGS };
}

export function writeSettings(storage, settings) {
  const normalized = normalizeSettings(settings);
  if (!storage || typeof storage.setItem !== 'function') return normalized;
  try {
    storage.setItem(SETTINGS_KEY, JSON.stringify({ ...normalized, look: LOOK_VERSION }));
  } catch {
    // Ignore quota or disabled storage errors.
  }
  return normalized;
}

/**
 * Applies appearance settings via data-* attributes on the document root (CSP-safe, no inline CSS).
 */
export function applySettingsToRoot(root, settings) {
  if (!root || !root.dataset) return;
  const s = normalizeSettings(settings);
  if (s.theme === 'light' || s.theme === 'dark') {
    root.dataset.theme = s.theme;
  } else {
    delete root.dataset.theme;
  }
  root.dataset.accent = s.accent;
  if (s.textSize && s.textSize !== 'medium') {
    root.dataset.text = s.textSize;
  } else {
    delete root.dataset.text;
  }
  if (s.density && s.density !== 'roomy') {
    root.dataset.density = s.density;
  } else {
    delete root.dataset.density;
  }
  if (s.technical) {
    root.dataset.technical = 'true';
  } else {
    delete root.dataset.technical;
  }
}

export function detectDeviceNoun(linkKind, userAgent = '', width = 0) {
  if (linkKind === 'http') return 'browser';
  const ua = String(userAgent || '');
  if (/iPad|Tablet/i.test(ua)) return 'tablet';
  if (/Android/i.test(ua)) {
    return /Mobile/i.test(ua) || (width > 0 && width < 720) ? 'phone' : 'tablet';
  }
  if (/iPhone|iPod|Mobile/i.test(ua)) return 'phone';
  if (width > 0 && width < 600) return 'phone';
  if (width >= 600 && width < 1024 && /Touch/i.test(ua)) return 'tablet';
  return 'computer';
}

/** How often machines are checked, as the one value shown beside "Machine list". */
export function describeRefreshing(settings) {
  const s = normalizeSettings(settings);
  if (s.refreshSeconds === 0) return 'Manual';
  if (s.refreshSeconds === 60) return 'Every minute';
  return `Every ${s.refreshSeconds} s`;
}

/**
 * Builds `device.invite` arguments matching the node's live tool schema:
 * - When `device.invite` accepts both `name` and `role` and a role is given, sends `{ name, role }`
 *   (never `principal` + `role` together, which the node refuses).
 * - Otherwise sends `{ principal }` (plus `role` only if the schema accepts `role` without `name`).
 * - Includes `allow_owner: true` only when the schema accepts it and `allowOwner` is explicitly set.
 */
export function buildDeviceInviteArgs(inviteSpec, { label, role, validMinutes, allowOwner = false }) {
  const props = inviteSpec?.input_schema?.properties || {};
  const hasName = Boolean(props.name);
  const hasRole = Boolean(props.role);
  const hasAllowOwner = Boolean(props.allow_owner);
  const who = String(label || '').trim();
  const trimmedRole = String(role || '').trim();
  const args = { valid_minutes: validMinutes };

  if (hasName && hasRole && trimmedRole) {
    args.name = who;
    args.role = trimmedRole;
  } else {
    args.principal = who;
    if (hasRole && trimmedRole) args.role = trimmedRole;
  }
  if (hasAllowOwner && allowOwner) {
    args.allow_owner = true;
  }
  return args;
}

/**
 * Builds `device.remove` arguments, preferring the unique pairing `id` when present so two paired
 * devices sharing a display name can still be removed unambiguously. A device that another Legion
 * on the same computer let in is only removed when the call says so.
 */
export function buildDeviceRemoveArgs(device) {
  const args = device?.id ? { id: device.id } : { name: device?.name };
  if (device?.foreign) args.foreign = true;
  return args;
}

/**
 * Builds the `device.set` arguments that turn `device` into what the person chose, or `null` when
 * nothing changed. `allow_owner` is sent only for an owner-strength role the person confirmed.
 */
export function buildDeviceSetArgs(device, { name = '', role = '', ownerStrength = false, allowOwner = false } = {}) {
  const args = device?.id ? { id: device.id } : { name: device?.name };
  const rename = String(name || '').trim();
  let changed = false;
  if (rename && rename !== device?.name) {
    args.rename = rename;
    changed = true;
  }
  if (role && role !== device?.role) {
    args.role = role;
    if (ownerStrength && allowOwner) args.allow_owner = true;
    changed = true;
  }
  return changed ? args : null;
}

const PAIRING_ID_RE = /^[0-9a-f]{32}$/;

/**
 * Whether `value` has the exact shape of a Legion pairing id (32 lowercase hex digits).
 */
export function isPairingId(value) {
  return typeof value === 'string' && PAIRING_ID_RE.test(value);
}

/**
 * Resolves an `#/settings/connections/incoming/<item>` route segment against `device.list`.
 * When `routeItem` is a pairing id, matches strictly by `device.id` and never by a device name
 * that happens to equal that id.
 */
export function findIncomingDevice(devices, routeItem) {
  const list = Array.isArray(devices) ? devices : [];
  const target = String(routeItem || '');
  if (!target) return null;
  if (isPairingId(target)) {
    return list.find((d) => d?.id === target) || null;
  }
  return (
    list.find((d) => d?.id === target) ||
    list.find((d) => !d?.id && d?.name === target) ||
    list.find((d) => d?.name === target) ||
    null
  );
}

/**
 * Splits a role's one-line description into a short title and the rest, so a list of roles can be
 * read at a glance: "look only (read status and files)" is "Look only" and "Read status and files".
 * The words stay the machine's own; only a role without any falls back to its name.
 */
export function splitRoleDescription(description, roleName = '') {
  const text = String(description || '').trim().replace(/\s+—\s+/g, ', ');
  if (!text) return { title: sentenceCase(roleName), detail: '' };
  const m = text.match(/^([^,(]+)(?:,\s*|\s*\()(.*)$/);
  let title = (m ? m[1] : text).trim();
  let detail = (m ? m[2] : '').trim();
  const opens = (detail.match(/\(/g) || []).length;
  if (detail.endsWith(')') && (detail.match(/\)/g) || []).length > opens) detail = detail.slice(0, -1);
  if (title === 'custom' && roleName) title = roleName;
  return { title: sentenceCase(title), detail: sentenceCase(detail) };
}

function sentenceCase(text) {
  const s = String(text || '');
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : '';
}

const SHORT_ACCESS = {
  owner: 'Everything',
  operator: 'Operate',
  editor: 'Change files',
  observer: 'Look only',
  nobody: 'No access',
};

/** A role as one or two words, from the machine's own description when it gave one. */
export function shortAccess(role, roleDescriptions = {}) {
  const name = String(role || '').trim();
  if (!name) return '';
  if (name !== 'nobody' && roleDescriptions?.[name]) {
    return splitRoleDescription(roleDescriptions[name], name).title;
  }
  return SHORT_ACCESS[name] || sentenceCase(name);
}

/**
 * How a device that may use this machine stands: `{ kind, value, warn, explain }`. `value` is the
 * one fact its row shows, `explain` the sentence its page opens with (never a raw command).
 */
export function describeIncomingDevice(dev, { roleDescriptions = {}, node = '' } = {}) {
  const here = node || 'this machine';
  const status = String(dev?.status || '');
  if (dev?.quarantined) {
    return {
      kind: 'approve',
      value: 'Needs approval',
      warn: true,
      explain: `The device that let it in was removed. It cannot use ${here} until you allow it.`,
    };
  }
  if (dev?.unconfirmed) {
    return {
      kind: 'unfinished',
      value: 'Pairing not finished',
      warn: false,
      explain: 'It has not connected since it was paired. Remove it if it never will.',
    };
  }
  if (/conflicting role/i.test(status)) {
    return {
      kind: 'conflict',
      value: 'Access disputed',
      warn: true,
      explain: 'Two machines gave this device different access, so it has none here. Choose which it gets.',
    };
  }
  if (dev?.foreign) {
    return {
      kind: 'foreign',
      value: dev?.missing_home ? 'Left over' : 'Another Legion',
      warn: false,
      explain: dev?.missing_home
        ? 'A Legion that is no longer on this computer let it in, and it can still connect.'
        : 'Another Legion on this computer let it in.',
    };
  }
  if (/^not active here/i.test(status)) {
    return {
      kind: 'inactive',
      value: 'Not active',
      warn: true,
      explain: `${here} does not accept this device. Remove it and pair it again.`,
    };
  }
  return {
    kind: dev?.local_only ? 'local_only' : 'ok',
    value: shortAccess(dev?.role, roleDescriptions) || 'Allowed in',
    warn: false,
    explain: dev?.local_only
      ? `Only ${here} knows this device. Pair it again to use it with your other machines.`
      : '',
  };
}

/** Whether `dev` is the very device this interface runs on: only a name of its own can prove it. */
export function isOwnDevice(dev, whoami) {
  const principal = String(whoami?.principal || '');
  return principal.startsWith('device:') && dev?.principal === principal;
}

/** Whole minutes, hours or days until an invite expires; `null` once it has. */
export function inviteTimeLeft(expires, nowMs = Date.now()) {
  const at = Date.parse(expires);
  if (!Number.isFinite(at)) return '';
  const min = Math.ceil((at - nowMs) / 60_000);
  if (min <= 0) return null;
  if (min < 60) return `${min} min left`;
  const hours = Math.round(min / 60);
  if (hours < 24) return `${hours} h left`;
  return `${Math.round(hours / 24)} d left`;
}

/** The role devices.toml's text has on file for a device, or `''`. One that waits for approval shows none. */
export function recordedDeviceRole(toml, id) {
  const [, section = ''] = String(toml || '').split(new RegExp(`^\\[devices\\.(?:${id}|"${id}")\\]\\s*$`, 'm'));
  return /^role\s*=\s*"([^"]+)"/m.exec(section.split(/^\[/m)[0])?.[1] || '';
}

/** What a machine's list of outcomes says about the others: the ones that did not take a change. */
export function missedByFleet(result) {
  return Object.entries(result?.fleet || {})
    .filter(([, outcome]) => outcome?.status !== 'synced')
    .map(([machine]) => machine);
}

/**
 * Plain-language notice after `device.remove` succeeds, or `null` when nothing extra needs
 * attention. Never lists fleet machines as still trusting a `local_only` device.
 */
export function formatDeviceRemovedNotice(device, result) {
  const name = device?.name || result?.name || 'This device';
  const stillTrusted = device?.local_only ? [] : (result?.still_trusted_by || []).filter(Boolean);
  const jobs = result?.jobs_left_running?.length || 0;
  const lines = [];
  if (stillTrusted.length > 0) {
    const verb = stillTrusted.length === 1 ? 'was unreachable and still trusts' : 'were unreachable and still trust';
    lines.push(`${name} was removed here, but ${stillTrusted.join(', ')} ${verb} it until the next sync.`);
  }
  if (result?.sessions_not_ended) lines.push(`What ${name} has open now could not be closed.`);
  if (jobs > 0) lines.push(`${jobs === 1 ? 'A job' : `${jobs} jobs`} it started still ${jobs === 1 ? 'runs' : 'run'}.`);
  return lines.join(' ') || null;
}

function stripTomlComment(line) {
  let quote = null;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (quote === '"') {
      if (escaped) {
        escaped = false;
      } else if (ch === '\\') {
        escaped = true;
      } else if (ch === '"') {
        quote = null;
      }
      continue;
    }
    if (quote === "'") {
      if (ch === "'") quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (ch === '#') {
      return line.slice(0, i);
    }
  }
  return line;
}

function unquoteTomlString(raw) {
  const s = String(raw || '').trim();
  if (s.length >= 2 && s.startsWith('"') && s.endsWith('"')) {
    try {
      return JSON.parse(s);
    } catch {
      return s.slice(1, -1);
    }
  }
  if (s.length >= 2 && s.startsWith("'") && s.endsWith("'")) {
    return s.slice(1, -1);
  }
  return s;
}

function parseTomlKeySegments(header) {
  const segments = [];
  let i = 0;
  const n = header.length;
  while (i < n) {
    while (i < n && (header[i] === ' ' || header[i] === '\t')) i += 1;
    if (i >= n) break;
    if (header[i] === '"' || header[i] === "'") {
      const q = header[i];
      const start = i;
      i += 1;
      let escaped = false;
      while (i < n) {
        if (q === '"' && escaped) {
          escaped = false;
        } else if (q === '"' && header[i] === '\\') {
          escaped = true;
        } else if (header[i] === q) {
          i += 1;
          break;
        }
        i += 1;
      }
      segments.push(unquoteTomlString(header.slice(start, i)));
    } else {
      const start = i;
      while (i < n && header[i] !== '.' && header[i] !== ' ' && header[i] !== '\t') i += 1;
      segments.push(header.slice(start, i));
    }
    while (i < n && (header[i] === ' ' || header[i] === '\t')) i += 1;
    if (header[i] === '.') i += 1;
  }
  return segments;
}

function parseTomlStringArray(raw) {
  const out = [];
  const s = String(raw || '');
  let i = 0;
  const n = s.length;
  while (i < n) {
    const ch = s[i];
    if (ch === '"' || ch === "'") {
      const start = i;
      i += 1;
      let escaped = false;
      while (i < n) {
        if (ch === '"' && escaped) {
          escaped = false;
        } else if (ch === '"' && s[i] === '\\') {
          escaped = true;
        } else if (s[i] === ch) {
          i += 1;
          break;
        }
        i += 1;
      }
      out.push(unquoteTomlString(s.slice(start, i)));
    } else {
      i += 1;
    }
  }
  return out;
}

function arrayBracketDelta(text) {
  let depth = 0;
  let quote = null;
  let escaped = false;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (quote === '"') {
      if (escaped) escaped = false;
      else if (ch === '\\') escaped = true;
      else if (ch === '"') quote = null;
      continue;
    }
    if (quote === "'") {
      if (ch === "'") quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") quote = ch;
    else if (ch === '[') depth += 1;
    else if (ch === ']') depth -= 1;
  }
  return depth;
}

/**
 * Extracts `[principals.*]` role assignments and `[roles.*]` allow/deny rule lists from
 * `policy.toml` text so the invite screen can detect owner-strength identities and roles.
 */
export function parsePolicyForInvite(tomlText) {
  const principals = {};
  const roles = {};
  if (typeof tomlText !== 'string' || !tomlText.trim()) {
    return { principals, roles };
  }

  let section = null; // { kind: 'principal' | 'role' | 'principals' | 'roles', name?: string }
  let pendingArray = null; // { roleName: string, field: 'allow' | 'deny', buf: string, depth: number }

  for (const rawLine of tomlText.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;

    if (pendingArray) {
      pendingArray.buf += ` ${line}`;
      pendingArray.depth += arrayBracketDelta(line);
      if (pendingArray.depth <= 0) {
        roles[pendingArray.roleName][pendingArray.field] = parseTomlStringArray(pendingArray.buf);
        pendingArray = null;
      }
      continue;
    }

    if (line.startsWith('[') && line.endsWith(']') && !line.startsWith('[[')) {
      const segs = parseTomlKeySegments(line.slice(1, -1));
      if (segs[0] === 'principals' && segs.length === 2 && segs[1]) {
        section = { kind: 'principal', name: segs[1] };
      } else if (segs[0] === 'roles' && segs.length === 2 && segs[1]) {
        section = { kind: 'role', name: segs[1] };
        if (!roles[segs[1]]) roles[segs[1]] = { allow: [], deny: [] };
      } else if (segs[0] === 'principals' && segs.length === 1) {
        section = { kind: 'principals' };
      } else if (segs[0] === 'roles' && segs.length === 1) {
        section = { kind: 'roles' };
      } else {
        section = null;
      }
      continue;
    }

    const eqIdx = line.indexOf('=');
    if (eqIdx <= 0 || !section) continue;
    const key = unquoteTomlString(line.slice(0, eqIdx));
    const val = line.slice(eqIdx + 1).trim();

    if (section.kind === 'principal' && key === 'role') {
      principals[section.name] = unquoteTomlString(val);
    } else if (section.kind === 'principals' && val.startsWith('{') && val.endsWith('}')) {
      const m = val.match(/\brole\s*=\s*("[^"]*"|'[^']*')/);
      if (m) principals[key] = unquoteTomlString(m[1]);
    } else if (section.kind === 'role' && (key === 'allow' || key === 'deny')) {
      const depth = arrayBracketDelta(val);
      if (depth <= 0) {
        roles[section.name][key] = parseTomlStringArray(val);
      } else {
        pendingArray = { roleName: section.name, field: key, buf: val, depth };
      }
    }
  }

  return { principals, roles };
}

function globMatches(pattern, text) {
  let p = 0;
  let t = 0;
  let star = -1;
  let match = 0;
  while (t < text.length) {
    if (p < pattern.length && (pattern[p] === '?' || pattern[p] === text[t])) {
      p += 1;
      t += 1;
    } else if (p < pattern.length && pattern[p] === '*') {
      star = p;
      match = t;
      p += 1;
    } else if (star !== -1) {
      p = star + 1;
      match += 1;
      t = match;
    } else {
      return false;
    }
  }
  while (p < pattern.length && pattern[p] === '*') p += 1;
  return p === pattern.length;
}

function isWhoamiOwnerStrength(whoami) {
  if (!whoami) return false;
  if (whoami.role === 'owner') return true;
  if (Array.isArray(whoami.tools) && whoami.tools.includes('config.write')) return true;
  return false;
}

function ruleMatchesConfigWrite(rule) {
  if (rule === 'effect:admin') return true;
  if (typeof rule !== 'string' || !rule || rule.startsWith('effect:')) return false;
  return globMatches(rule, 'config.write');
}

function ruleIsBroadAdmin(rule) {
  if (rule === 'effect:admin') return true;
  return typeof rule === 'string' && rule.length > 0 && /^\*+$/.test(rule);
}

/**
 * Whether `roleName` has owner-strength permissions on this node: the built-in `owner` role, or
 * a policy role allowing `effect:admin` or `config.write` (which can rewrite `policy.toml`).
 */
export function isRoleOwnerStrength(roleName, { policy = null, whoami = null } = {}) {
  const trimmed = String(roleName || '').trim();
  if (!trimmed || trimmed === 'nobody') return false;
  if (trimmed === 'owner') return true;
  const def = policy?.roles?.[trimmed];
  if (def) {
    const allow = Array.isArray(def.allow) ? def.allow : [];
    const deny = Array.isArray(def.deny) ? def.deny : [];
    const allowsBroadAdmin = allow.some(ruleIsBroadAdmin) && !deny.some(ruleIsBroadAdmin);
    const allowsConfigWrite =
      allow.some(ruleMatchesConfigWrite) && !deny.some(ruleMatchesConfigWrite);
    return allowsBroadAdmin || allowsConfigWrite;
  }
  if (whoami?.role && trimmed === whoami.role) {
    return isWhoamiOwnerStrength(whoami);
  }
  return false;
}

/**
 * Whether the current invite form targets an owner-strength role or identity on this node.
 */
export function isInviteOwnerStrength({
  label = '',
  role = '',
  usesRoleName = false,
  policy = null,
  whoami = null,
  incomingDevices = [],
} = {}) {
  if (usesRoleName) {
    return isRoleOwnerStrength(role, { policy, whoami });
  }
  const who = String(label || '').trim();
  if (!who) return false;
  if (who === 'owner') return true;

  const policyRole = policy?.principals?.[who] || null;
  if (policyRole) {
    return isRoleOwnerStrength(policyRole, { policy, whoami });
  }
  if (whoami?.principal && who === whoami.principal) {
    return isWhoamiOwnerStrength(whoami);
  }
  const matchedDevice = (incomingDevices || []).find((d) => d?.principal === who && d?.role);
  if (matchedDevice) {
    return isRoleOwnerStrength(matchedDevice.role, { policy, whoami });
  }
  return false;
}

function joinNamesPlain(names) {
  const list = (names || []).filter(Boolean);
  if (list.length === 0) return '';
  if (list.length === 1) return list[0];
  if (list.length === 2) return `${list[0]} and ${list[1]}`;
  return `${list.slice(0, -1).join(', ')} and ${list[list.length - 1]}`;
}

/**
 * Plain-language summary of which fleet machines received this device right after pairing
 * and which will receive it at their next sync (distinguishing `partial` from `not_reached`).
 */
export function formatPairSyncNotice(lastPaired, technical = false) {
  if (!lastPaired || typeof lastPaired !== 'object') return null;
  const node = String(lastPaired.node || '').trim();
  const synced = Array.isArray(lastPaired.synced) ? lastPaired.synced.filter(Boolean) : [];
  const rawPending = Array.isArray(lastPaired.not_synced) ? lastPaired.not_synced : [];
  const partialPeers = [];
  const unreachedPeers = [];
  for (const item of rawPending) {
    const peerNode = typeof item === 'string' ? item : item?.node;
    if (!peerNode) continue;
    const status = typeof item === 'object' ? String(item?.status || '') : '';
    const reason = typeof item === 'object' && item?.reason ? String(item.reason) : '';
    if (status === 'partial') {
      partialPeers.push({ node: peerNode, reason });
    } else {
      unreachedPeers.push({ node: peerNode, reason });
    }
  }
  if (synced.length === 0 && partialPeers.length === 0 && unreachedPeers.length === 0) return null;

  const syncedNames = joinNamesPlain(synced);
  const title =
    synced.length > 0
      ? `Paired with ${node || 'this machine'} and shared with ${syncedNames}.`
      : `Paired with ${node || 'this machine'}.`;

  if (partialPeers.length === 0 && unreachedPeers.length === 0) {
    return {
      kind: 'neutral',
      title,
      detail: null,
    };
  }

  const parts = [];
  if (partialPeers.length > 0) {
    const names = joinNamesPlain(partialPeers.map((p) => p.node));
    let part = `${names} received removals, but not this device yet — it will get this device at the next sync.`;
    if (technical) {
      const reasons = partialPeers
        .filter((p) => p.reason)
        .map((p) => `${p.node}: ${p.reason}`);
      if (reasons.length > 0) {
        part = `${part} (${reasons.join('; ')})`;
      }
    }
    parts.push(part);
  }
  if (unreachedPeers.length > 0) {
    const names = joinNamesPlain(unreachedPeers.map((p) => p.node));
    parts.push(`${names} did not answer and will get this device at the next sync.`);
  }

  let detail = parts.join(' ');
  if (technical) {
    const cmd =
      String(lastPaired.sync_command || '').trim() ||
      'legion fleet.sync direction=push documents=\'["devices.toml"]\'';
    detail = `${detail} Run \`${cmd}\` to sync now.`;
  }
  return {
    kind: 'warn',
    title,
    detail,
  };
}

/**
 * Formats a multi-introducer disagreement for Settings -> Connections.
 * Plain mode gives one calm sentence naming the introducers and target machine; technical mode
 * includes each introducer's reported address, port, user, and host-key fingerprints.
 */
export function formatDisagreementNotice(disagreement, technical = false) {
  if (!disagreement || typeof disagreement !== 'object' || !disagreement.machine) return null;
  const reports = Array.isArray(disagreement.reports) ? disagreement.reports : [];
  const reporters = reports.map((r) => String(r?.reported_by || '').trim()).filter(Boolean);
  const who =
    reporters.length === 0
      ? 'Paired machines'
      : reporters.length === 1
        ? reporters[0]
        : reporters.length === 2
          ? `${reporters[0]} and ${reporters[1]}`
          : `${reporters.slice(0, -1).join(', ')} and ${reporters[reporters.length - 1]}`;
  const title = `${who} describe ${disagreement.machine} differently; not connecting to it directly`;
  const details = technical
    ? reports.map((r) => {
        const hosts = Array.isArray(r?.hosts) && r.hosts.length > 0 ? r.hosts.join(', ') : 'unknown';
        const port = r?.port ? `:${r.port}` : '';
        const user = r?.user ? `${r.user}@` : '';
        const fps =
          Array.isArray(r?.fingerprints) && r.fingerprints.length > 0
            ? r.fingerprints.join(', ')
            : 'no fingerprint';
        return `${r.reported_by}: ${user}${hosts}${port} (${fps})`;
      })
    : [];
  return {
    machine: disagreement.machine,
    title,
    details,
  };
}

/**
 * A paired machine stored under `local`, the name the desktop app keeps for this computer. Older
 * versions could pair one; while it is stored, this computer isn't available, so Settings asks to
 * forget it. Only the app's backend sets `reserved_name`, and only where this computer has its
 * own connection, so the phone apps never show it.
 */
export function isReservedNameConnection(entry) {
  return Boolean(entry?.reserved_name) && entry?.via !== 'local' && !entry?.isLocalComputer;
}

export const RESERVED_NAME_HINT =
  "Legion keeps that name for this computer, so this computer isn't available while that machine is paired. Forget it, then pair it again under another name.";

/**
 * Describes how this device reaches a machine for Settings -> Connections: `short` for its row,
 * `label` and `hint` for its page. Never exposes tool names when `technical` is false.
 */
export function describeConnectionRoute(entry, technical = false) {
  if (entry?.via === 'local' || entry?.isLocalComputer) {
    return {
      kind: 'direct',
      short: 'This computer',
      label: 'This computer',
      hint: null,
      isWarning: false,
      isIdentityChanged: false,
    };
  }

  const node = entry?.node || 'this machine';
  const idChanged = entry?.identity_changed || null;
  const route = idChanged ? 'identity_changed' : entry?.route || 'direct';

  if (route === 'identity_changed') {
    const reporter = idChanged?.reported_by || entry?.route_via || entry?.learned_from || 'another machine';
    const isPaired = Boolean(idChanged?.is_paired || entry?.origin === 'paired');
    const hasConflicts = Array.isArray(idChanged?.conflicts) && idChanged.conflicts.length > 0;
    const hint = isPaired
      ? `${reporter} reported a different host key for ${node}. Because this device paired with ${node} directly, its saved keys were not changed; pair with ${node} again if its identity really changed.`
      : hasConflicts
        ? `Machines disagree on the new identity for ${node}. Review the reports before deciding whether to dismiss or pair directly.`
        : `${reporter} reported a change for ${node}. Review the details and accept only if ${node} was reinstalled or its keys or address changed.`;
    return {
      kind: 'identity_changed',
      short: 'Identity changed',
      label: 'Identity changed',
      hint,
      isWarning: true,
      isIdentityChanged: true,
    };
  }

  if (route === 'not_synced') {
    const introducer = entry?.learned_from || entry?.route_via || 'another machine';
    return {
      kind: 'not_synced',
      short: 'Not shared yet',
      label: `not yet: ${introducer} has not passed this device on to it`,
      hint: technical
        ? `Run \`legion fleet.sync\` on ${introducer}.`
        : 'Ask the owner to sync the machines',
      isWarning: false,
      isIdentityChanged: false,
    };
  }

  if (route === 'relay') {
    const via = entry?.route_via || 'another machine';
    return {
      kind: 'relay',
      short: `Through ${via}`,
      label: `through ${via}`,
      hint: null,
      isWarning: false,
      isIdentityChanged: false,
    };
  }

  return {
    kind: 'direct',
    short: 'Direct',
    label: 'directly',
    hint: null,
    isWarning: false,
    isIdentityChanged: false,
  };
}

/**
 * Formats a stored learn-rejection entry for Settings -> Connections when Technical details is on.
 */
export function formatLearnRejectionTechnical(rejection) {
  if (!rejection || typeof rejection !== 'object' || !rejection.reason) return null;
  const code = rejection.code ? ` (${rejection.code})` : '';
  const by = rejection.reported_by ? ` — reported by ${rejection.reported_by}` : '';
  return `Direct route skipped${code}: ${rejection.reason}${by}`;
}

/**
 * Lists relay-only machines known via `linkState.routes`, `linkState.learn_rejections`, or the
 * live fleet snapshot that do not have their own direct node entry in `linkState.nodes`.
 */
export function buildRelayedConnections(linkState, snapshot) {
  const nodes = Array.isArray(linkState?.nodes) ? linkState.nodes : [];
  const directNodes = new Set(nodes.map((n) => n?.node).filter(Boolean));
  const localEntry = nodes.find((n) => n?.via === 'local' || n?.isLocalComputer) || null;
  const hasLocalComputer = Boolean(localEntry);
  const localDisplay = localEntry?.node || 'This computer';
  const localSelfNames = new Set();
  if (hasLocalComputer) {
    localSelfNames.add('local');
    localSelfNames.add('This computer');
    if (localEntry?.node) localSelfNames.add(localEntry.node);
    for (const m of snapshot?.machines || []) {
      if (m?.this_node && m?.name) localSelfNames.add(m.name);
    }
  }
  const isDirectOrLocal = (name) => !name || directNodes.has(name) || localSelfNames.has(name);
  const normalizeHop = (name) => {
    if (!name) return null;
    if (hasLocalComputer && name === 'local') return localDisplay;
    return name;
  };
  const fallbackVia = normalizeHop(nodes[0]?.node || null);
  const routes = linkState?.routes && typeof linkState.routes === 'object' ? linkState.routes : {};
  const rejectionByMachine = new Map();
  if (Array.isArray(linkState?.learn_rejections)) {
    for (const rej of linkState.learn_rejections) {
      if (!rej?.machine || isDirectOrLocal(rej.machine)) continue;
      if (!rejectionByMachine.has(rej.machine)) {
        const normalizedRej =
          hasLocalComputer && rej.reported_by === 'local'
            ? { ...rej, reported_by: localDisplay }
            : rej;
        rejectionByMachine.set(rej.machine, normalizedRej);
      }
    }
  }
  const byName = new Map();

  for (const [name, info] of Object.entries(routes)) {
    if (isDirectOrLocal(name)) continue;
    byName.set(name, {
      node: name,
      route: info?.kind || 'relay',
      route_via: normalizeHop(info?.via) || fallbackVia,
      learned_from: normalizeHop(info?.introducer) || null,
      identity_changed: null,
      learn_rejection: rejectionByMachine.get(name) || null,
      relayedOnly: true,
    });
  }

  for (const m of snapshot?.machines || []) {
    if ((hasLocalComputer && m?.this_node) || isDirectOrLocal(m?.name) || byName.has(m.name)) {
      continue;
    }
    byName.set(m.name, {
      node: m.name,
      route: 'relay',
      route_via: fallbackVia,
      learned_from: null,
      identity_changed: null,
      learn_rejection: rejectionByMachine.get(m.name) || null,
      relayedOnly: true,
    });
  }

  for (const [name, rej] of rejectionByMachine.entries()) {
    if (isDirectOrLocal(name) || byName.has(name)) continue;
    byName.set(name, {
      node: name,
      route: 'relay',
      route_via: normalizeHop(rej?.reported_by) || fallbackVia,
      learned_from: null,
      identity_changed: null,
      learn_rejection: rej,
      relayedOnly: true,
    });
  }

  return Array.from(byName.values()).sort((a, b) => (a.node < b.node ? -1 : a.node > b.node ? 1 : 0));
}

function ruleMatchesToolSpec(rule, spec) {
  if (typeof rule !== 'string' || !rule) return false;
  if (rule.startsWith('effect:')) {
    return spec?.effect === rule.slice('effect:'.length);
  }
  return globMatches(rule, String(spec?.name || ''));
}

function analyzePolicyRole(roleName, policy, tools = []) {
  const trimmed = String(roleName || '').trim();
  if (trimmed === 'owner') {
    return {
      read: true,
      write: true,
      exec: true,
      power: true,
      destroy: true,
      admin: true,
      broadWrite: true,
      broadExec: true,
      broadAdmin: true,
      canWritePolicy: true,
      hasUnknownToolRule: false,
      ownerStrength: true,
      allow: ['*'],
    };
  }
  const def = policy?.roles?.[trimmed];
  if (!def || !Array.isArray(def.allow)) return null;
  const allow = def.allow;
  const deny = Array.isArray(def.deny) ? def.deny : [];
  const toolList = Array.isArray(tools) ? tools : [];

  const eff = {
    read: false,
    write: false,
    exec: false,
    power: false,
    destroy: false,
    admin: false,
    broadWrite: false,
    broadExec: false,
    broadAdmin: false,
    canWritePolicy: false,
    hasUnknownToolRule: false,
    ownerStrength: false,
    allow,
  };

  if (allow.length === 0) return eff;

  const isDeniedEffect = (effectName) =>
    deny.some((r) => r === `effect:${effectName}` || ruleIsBroadAdmin(r));

  for (const rule of allow) {
    if (ruleIsBroadAdmin(rule)) {
      if (!isDeniedEffect('read')) eff.read = true;
      if (!isDeniedEffect('write')) {
        eff.write = true;
        eff.broadWrite = true;
      }
      if (!isDeniedEffect('exec')) {
        eff.exec = true;
        eff.broadExec = true;
      }
      if (!isDeniedEffect('power')) eff.power = true;
      if (!isDeniedEffect('destroy')) eff.destroy = true;
      if (!isDeniedEffect('admin')) {
        eff.admin = true;
        eff.broadAdmin = true;
      }
    } else if (rule === 'effect:read' && !isDeniedEffect('read')) {
      eff.read = true;
    } else if (rule === 'effect:write' && !isDeniedEffect('write')) {
      eff.write = true;
      eff.broadWrite = true;
    } else if (rule === 'effect:exec' && !isDeniedEffect('exec')) {
      eff.exec = true;
      eff.broadExec = true;
    } else if (rule === 'effect:power' && !isDeniedEffect('power')) {
      eff.power = true;
    } else if (rule === 'effect:destroy' && !isDeniedEffect('destroy')) {
      eff.destroy = true;
    } else if (rule === 'effect:admin' && !isDeniedEffect('admin')) {
      eff.admin = true;
      eff.broadAdmin = true;
    }
  }

  if (allow.some(ruleMatchesConfigWrite) && !deny.some(ruleMatchesConfigWrite)) {
    eff.canWritePolicy = true;
    eff.admin = true;
  }

  if (toolList.length > 0) {
    for (const spec of toolList) {
      const allowed = allow.some((r) => ruleMatchesToolSpec(r, spec));
      const denied = deny.some((r) => ruleMatchesToolSpec(r, spec));
      if (allowed && !denied) {
        if (spec.effect === 'read') eff.read = true;
        else if (spec.effect === 'write') eff.write = true;
        else if (spec.effect === 'exec') eff.exec = true;
        else if (spec.effect === 'power') eff.power = true;
        else if (spec.effect === 'destroy') eff.destroy = true;
        else if (spec.effect === 'admin') eff.admin = true;
        if (spec.name === 'config.write') eff.canWritePolicy = true;
      }
    }
    for (const rule of allow) {
      if (rule.startsWith('effect:') || ruleIsBroadAdmin(rule)) continue;
      if (!toolList.some((spec) => globMatches(rule, String(spec?.name || '')))) {
        eff.hasUnknownToolRule = true;
      }
    }
  } else {
    for (const rule of allow) {
      if (rule.startsWith('effect:') || ruleIsBroadAdmin(rule)) continue;
      if (ruleMatchesConfigWrite(rule)) continue;
      eff.hasUnknownToolRule = true;
    }
  }

  // Any admin tool, as the node counts it: each one is a way to more.
  eff.ownerStrength = eff.admin || eff.canWritePolicy;
  return eff;
}

/**
 * Normalizes the reply from the node's `device.roles` tool (`[{name, description, strongest_effect, owner_strength}]`
 * or `{ roles: [...] }`). Preserves the node-supplied `description` and `owner_strength` verbatim.
 */
export function normalizeNodeRoles(result) {
  const list = Array.isArray(result)
    ? result
    : Array.isArray(result?.roles)
      ? result.roles
      : null;
  if (!list) return null;
  const out = [];
  const seen = new Set();
  for (const item of list) {
    const name = String(item?.name || '').trim();
    if (!name || name === 'nobody' || seen.has(name)) continue;
    seen.add(name);
    out.push({
      name,
      description: String(item?.description || '').trim(),
      strongestEffect: item?.strongest_effect || null,
      ownerStrength: Boolean(item?.owner_strength),
      fromNode: true,
    });
  }
  return out;
}

/**
 * Derives a plain-English role description strictly from the node's live `policy.toml` rules and
 * tool catalogue (matching `legion pair`'s rule analysis; never hardcoded by role name except
 * built-in `owner`).
 *
 * When `technical` is false, custom rule summaries omit raw tool names so plain mode stays free
 * of internal tool identifiers.
 */
export function describePolicyRolePlain(
  roleName,
  policy = null,
  { tools = [], technical = false } = {},
) {
  const trimmed = String(roleName || '').trim();
  if (!trimmed) return '';
  if (trimmed === 'owner') {
    return 'everything, including changing who may do what';
  }
  const eff = analyzePolicyRole(trimmed, policy, tools);
  if (!eff) return '';
  if (eff.allow.length === 0) return 'nothing (no actions allowed)';

  const summary = eff.allow.join(', ');
  const suffix = technical && summary ? `: ${summary}` : '';

  if (eff.admin) {
    if (eff.broadAdmin) {
      return 'everything, including changing who may do what (as strong as owner)';
    }
    if (eff.canWritePolicy) {
      return `everything, including changing who may do what (as strong as owner${suffix})`;
    }
    return `custom (allows admin${suffix})`;
  }
  if (eff.exec) {
    if (eff.broadExec && eff.write && !eff.hasUnknownToolRule) {
      return 'operate (read, change files, and run commands — as strong as this account)';
    }
    return `custom (allows running commands — as strong as this account${suffix})`;
  }
  if (eff.power) {
    return `custom (allows power controls${suffix})`;
  }
  if (eff.destroy) {
    return `custom (allows removing files or processes${suffix})`;
  }
  if (eff.hasUnknownToolRule) {
    return `custom${suffix ? ` (${summary})` : ''}`;
  }
  if (eff.write) {
    if (eff.broadWrite) {
      return 'change files (read and edit files, no running commands)';
    }
    return `custom (allows changing files${suffix})`;
  }
  if (eff.read) {
    return 'look only (read status and files, change nothing)';
  }
  return 'nothing (no actions allowed)';
}

const STANDARD_ROLE_ORDER = ['observer', 'editor', 'operator'];

/**
 * Builds the list of selectable roles for "Let another device in" from `policy.toml` + `owner`
 * (fallback path when `device.roles` is not offered by the node).
 */
export function extractInviteRoles(
  policy,
  roleProp,
  { allowOwner = true, tools = [], technical = false } = {},
) {
  const names = [];
  const seen = new Set();
  const push = (name) => {
    const s = String(name || '').trim();
    if (!s || s === 'nobody' || seen.has(s)) return;
    seen.add(s);
    names.push(s);
  };

  if (Array.isArray(roleProp?.enum) && roleProp.enum.length > 0) {
    for (const opt of roleProp.enum) push(opt);
  } else if (policy?.roles && typeof policy.roles === 'object') {
    const policyNames = Object.keys(policy.roles);
    for (const std of STANDARD_ROLE_ORDER) {
      if (policyNames.includes(std)) push(std);
    }
    for (const custom of [...policyNames].sort()) {
      if (custom !== 'owner') push(custom);
    }
    if (allowOwner || policyNames.includes('owner')) {
      push('owner');
    }
  }

  return names.map((name) => {
    const eff = analyzePolicyRole(name, policy, tools);
    return {
      name,
      description: describePolicyRolePlain(name, policy, { tools, technical }),
      ownerStrength: eff ? eff.ownerStrength : isRoleOwnerStrength(name, { policy }),
      fromNode: false,
    };
  });
}

/**
 * Checks a fan-out `device.list` (`on: "all"`) result to see which fleet machines received
 * `invitedDevice` and which have not yet.
 */
export function summarizeInvitedDeviceFleet(allResult, invitedDevice) {
  const results = allResult?.results && typeof allResult.results === 'object' ? allResult.results : {};
  const received = [];
  const pending = [];
  const targetId = invitedDevice?.id || null;
  const targetFp = invitedDevice?.fingerprint || null;
  const targetName = invitedDevice?.name || null;
  const targetPrincipal = invitedDevice?.principal || null;

  for (const machine of Object.keys(results).sort()) {
    const entry = results[machine];
    const devices = Array.isArray(entry?.ok?.devices) ? entry.ok.devices : null;
    if (!devices) {
      pending.push(machine);
      continue;
    }
    const found = devices.some((d) => {
      if (targetId && d?.id) return d.id === targetId;
      if (targetFp && d?.fingerprint) return d.fingerprint === targetFp;
      return Boolean(targetName && d?.name === targetName && (!targetPrincipal || d?.principal === targetPrincipal));
    });
    if (found) received.push(machine);
    else pending.push(machine);
  }

  return { received, pending };
}

/**
 * Plain-language notice for the invite screen once the other device has paired.
 */
export function formatInvitedDeviceSyncNotice(deviceName, summary, technical = false) {
  const who = String(deviceName || '').trim() || 'The new device';
  const received = Array.isArray(summary?.received) ? summary.received.filter(Boolean) : [];
  const pending = Array.isArray(summary?.pending) ? summary.pending.filter(Boolean) : [];

  const title = `${who} is paired.`;
  if (received.length > 0 && pending.length === 0) {
    return {
      kind: 'neutral',
      title,
      detail: `Received by ${joinNamesPlain(received)}.`,
    };
  }
  if (received.length > 0 && pending.length > 0) {
    let detail = `Received by ${joinNamesPlain(received)}. ${joinNamesPlain(pending)} will get it at the next sync.`;
    if (technical) {
      detail = `${detail} Run \`legion fleet.sync direction=push documents='["devices.toml"]'\` to sync now.`;
    }
    return {
      kind: 'warn',
      title,
      detail,
    };
  }
  if (pending.length > 0) {
    return {
      kind: 'warn',
      title,
      detail: `${joinNamesPlain(pending)} will get it at the next sync.`,
    };
  }
  return {
    kind: 'neutral',
    title,
    detail: 'Ready to connect.',
  };
}

const SUB_TITLES = {
  pair: 'Pair a machine',
  invite: 'Let a device in',
  incoming: 'Device',
};

export const PAGE_TITLES = {
  connections: 'Connections',
  appearance: 'Appearance',
  refreshing: 'Machine list',
  about: 'Updates',
  checkup: 'Check-up',
  sync: 'Shared settings',
  agents: 'AI agents',
  tokens: 'Access tokens',
  'custom-tools': 'Your tools',
  history: 'History',
  update: 'Update your machines',
  'add-machine': 'Add a machine',
};

/** The title of a settings page; `#/settings/device` is where Connections begins. */
export function settingsPageTitle(route) {
  const page = route?.page === 'device' ? 'connections' : route?.page;
  if (page === 'connections' && route?.sub) {
    return SUB_TITLES[route.sub] || route.item || PAGE_TITLES.connections;
  }
  return PAGE_TITLES[page] || 'Settings';
}
