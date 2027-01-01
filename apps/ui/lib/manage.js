// Pure helpers behind the screens in views/manage: check-up, versions, shared settings, machines,
// agents, tokens, history and custom tools.

// ── Reading one thing from every machine ────────────────────────────────────────────────────

/** "a", "a and b", "a, b and c". */
export function joinNames(names) {
  const list = (names || []).filter(Boolean);
  if (list.length < 2) return list[0] || '';
  return `${list.slice(0, -1).join(', ')} and ${list[list.length - 1]}`;
}

/**
 * Says which machines a fleet-wide screen does not cover, in as few lines as possible.
 * `reads` maps a machine's name to `{ error }`.
 */
export function describeGaps(machines = [], reads = new Map()) {
  const off = [];
  const old = [];
  const denied = [];
  for (const m of machines) {
    if (!m.reachable) {
      if (!m.asking && m.status !== 'asking') off.push(m.name);
      continue;
    }
    const error = reads.get(m.name)?.error;
    if (!error) continue;
    if (isTooOld(error)) old.push(m.name);
    else if (error.code === 'denied') denied.push(m.name);
  }
  const lines = [];
  if (denied.length) lines.push(`This device may not see this on ${joinNames(denied)}.`);
  if (old.length) lines.push(`${joinNames(old)} ${old.length === 1 ? 'needs' : 'need'} a newer Legion.`);
  if (off.length) lines.push(`${joinNames(off)} ${off.length === 1 ? 'is' : 'are'} off.`);
  return lines;
}

export function isTooOld(error) {
  return error?.code === 'unknown_tool' || error?.code === 'needs_newer_legion' || Boolean(error?.needsNewerLegion);
}

/** What failed for a reason `describeGaps` does not put into words, and the machines it failed on. */
export function unexplainedFailures(machines = [], reads = new Map()) {
  const failures = new Map();
  for (const { name, reachable } of machines) {
    const error = reachable && reads.get(name)?.error;
    if (!error || isTooOld(error) || error.code === 'denied') continue;
    const same = `${error.code} ${String(error.message).replaceAll(name, '')}`;
    if (failures.has(same)) failures.get(same).machines.push(name);
    else failures.set(same, { machines: [name], error });
  }
  return [...failures.values()];
}

// ── Check-up (meta.doctor) ──────────────────────────────────────────────────────────────────

const CHECK_TITLES = {
  disk: 'Storage',
  update: 'Legion version',
  clock: 'Clock',
  serve: 'Browser access',
  seal: 'Sealed connections',
  'power.pending': 'Power',
  install: 'Installation',
  path: 'Command line',
  linger: 'Background services',
  ssh: 'SSH',
  'fleet.self': 'Machine name',
  'fleet.devices': 'Paired devices',
};

export function checkTitle(check) {
  const id = String(check?.id || '');
  if (CHECK_TITLES[id]) return CHECK_TITLES[id];
  if (id.startsWith('devices.')) return 'Paired devices';
  if (id.startsWith('policy.')) return 'Roles';
  const name = String(check?.name || id || 'Check');
  return name.charAt(0).toUpperCase() + name.slice(1);
}

/**
 * `bad` is broken, `warn` wants a look, `ok` is as it should be. Setup advice such as "a role that
 * runs commands is as strong as the account" is true of nearly every machine, so it is no finding.
 */
export function checkLevel(check) {
  if (check?.ok === false) return 'bad';
  return check?.warning && check.group !== 'setup' ? 'warn' : 'ok';
}

/**
 * The one thing to do about a finding: run a repair here, or open the place it is dealt with.
 * Null leaves the node's own hint to say it.
 */
export function checkAction(check, machine, { owner = false } = {}) {
  if (checkLevel(check) === 'ok') return null;
  const id = String(check?.id || '');
  if (check.fix?.allowed && check.fix.kind === 'update') {
    return { label: 'Update', tool: 'meta.update', args: {} };
  }
  if (check.fix?.allowed && check.fix.kind === 'start_serve') {
    return { label: 'Start', tool: 'svc.start', args: { name: 'legion-serve.service', scope: 'user' } };
  }
  if (id === 'devices.rollback' && owner) {
    return { label: 'Clear', tool: 'meta.doctor', args: { acknowledge: 'devices-rollback', quick: true } };
  }
  if (id === 'disk') return { label: 'Files', route: { section: 'files', view: 'folder', machine, path: '~' } };
  if (id === 'power.pending') return { label: 'Power', route: { section: 'machines', machine, tab: 'power' } };
  if (id === 'fleet.devices') return { label: 'Compare', route: { section: 'actions', action: 'sync' } };
  if (id.startsWith('devices.')) return { label: 'Devices', route: { section: 'settings', page: 'connections' } };
  return null;
}

/** Splits every machine's checks into findings (worst first) and how many were fine. */
export function summarizeCheckups(reads) {
  const machines = [];
  let bad = 0;
  let warn = 0;
  for (const [machine, read] of reads) {
    const checks = Array.isArray(read?.value?.checks) ? read.value.checks : null;
    if (!checks) continue;
    const findings = checks
      .filter((c) => checkLevel(c) !== 'ok')
      .sort((a, b) => (checkLevel(a) === checkLevel(b) ? 0 : checkLevel(a) === 'bad' ? -1 : 1));
    bad += findings.filter((c) => checkLevel(c) === 'bad').length;
    warn += findings.filter((c) => checkLevel(c) === 'warn').length;
    machines.push({ machine, findings, checks, fine: checks.length - findings.length });
  }
  return { machines, bad, warn, total: bad + warn };
}

// ── Versions (meta.version and a dry run of meta.update) ────────────────────────────────────

/** Where one machine stands: `new`, `current`, `package` (apt or pacman updates it) or `unknown`. */
export function describeUpdate(version, dryRun, error) {
  const current = dryRun?.previous_version || version?.version || '';
  if (dryRun?.installed_version) {
    return dryRun.installed_version === current
      ? { state: 'current', current }
      : { state: 'new', current, next: dryRun.installed_version };
  }
  // The node says so when it runs something newer than the last release.
  if (/^Refusing to downgrade/.test(error?.message || '')) return { state: 'current', current };
  const manager = error?.details?.managed_by;
  if (manager) return { state: 'package', current, manager: manager === 'deb' ? 'apt' : manager };
  if (error?.code === 'denied') return { state: 'denied', current };
  if (error || dryRun) return { state: 'unknown', current, problem: error || null };
  return { state: 'checking', current };
}

/** One line for every machine's version together; `next` is the release some of them can get. */
export function summarizeVersions(rows, next = null, everyone = true) {
  const some = (state) => rows.some((r) => r.state === state);
  if (next) return `Legion ${next} is ready`;
  if (some('checking')) return 'Looking for a newer Legion…';
  if (some('unknown')) return 'Could not look for a newer Legion everywhere';
  if (rows.length && rows.every((r) => r.state === 'denied')) return 'This device may not update Legion';
  return rows.every((r) => r.state === 'current')
    ? `Every machine ${everyone ? 'has' : 'that answered has'} the newest Legion`
    : 'Nothing to update';
}

// ── Shared settings (fleet.sync) ────────────────────────────────────────────────────────────

const DOCUMENT_TITLES = {
  'devices.toml': 'Paired devices',
  'favorites.toml': 'Favourites',
  'fleet.toml': 'Machines',
  'policy.toml': 'Roles',
  'projects.toml': 'Projects',
};

export function documentTitle(name) {
  if (DOCUMENT_TITLES[name]) return DOCUMENT_TITLES[name];
  return String(name || '').replace(/^tools\.d\//, '').replace(/\.toml$/, '');
}

const SYNC_MOVES = {
  changed_here: 'send',
  only_here: 'send',
  changed_there: 'get',
  only_there: 'get',
  both: 'choose',
  conflict: 'choose',
  error: 'failed',
  partial: 'failed',
};

/** What differs on each machine, and which way each document should go. */
export function summarizeSync(result) {
  const here = result?.node || 'this machine';
  const machines = Object.entries(result?.results || {})
    .map(([machine, documents]) => ({
      machine,
      rows: Object.entries(documents || {})
        .map(([document, outcome]) => ({
          document,
          title: documentTitle(document),
          move: SYNC_MOVES[outcome?.status] || null,
          status: outcome?.status,
          error: outcome?.error || null,
        }))
        .filter((row) => row.move)
        .map((row) => ({ ...row, text: describeDifference(row, here, machine) })),
    }))
    .sort((a, b) => a.machine.localeCompare(b.machine));
  const unreachable = machines.filter(
    (m) => m.rows.length > 0 && m.rows.every((r) => ['unreachable', 'timeout'].includes(r.error?.code)),
  );
  const open = machines.filter((m) => m.rows.length > 0 && !unreachable.includes(m));
  const rows = open.flatMap((m) => m.rows);
  return {
    here,
    machines: open,
    same: machines.filter((m) => m.rows.length === 0).map((m) => m.machine),
    unreachable: unreachable.map((m) => m.machine),
    movable: rows.filter((r) => r.move === 'send' || r.move === 'get').length,
    undecided: rows.filter((r) => r.move === 'choose').length,
  };
}

function describeDifference({ status, error }, here, there) {
  if (status === 'changed_here') return `Newer on ${here}`;
  if (status === 'changed_there') return `Newer on ${there}`;
  if (status === 'only_here') return `Not on ${there} yet`;
  if (status === 'only_there') return `Not on ${here} yet`;
  if (status === 'both' || status === 'conflict') return 'Changed on both';
  return error?.message || 'Could not be compared';
}

/** The fleet.sync call that carries one document one way. */
export function syncArgs(machine, documents, move, { force = false } = {}) {
  const args =
    move === 'get'
      ? { direction: 'pull', from: machine, documents }
      : { direction: 'push', machines: [machine], documents };
  return force ? { ...args, force: true } : args;
}

/** Outcomes of a push or pull that did not go through, as `{ machine, document, error }`. */
export function syncFailures(result) {
  const out = [];
  for (const [machine, documents] of Object.entries(result?.results || {})) {
    for (const [document, outcome] of Object.entries(documents || {})) {
      if (['error', 'partial', 'conflict', 'skipped'].includes(outcome?.status)) {
        out.push({
          machine,
          document,
          error: outcome.error || {
            code: 'failed',
            message: outcome.detail || `${documentTitle(document)} could not be copied.`,
            machine,
          },
        });
      }
    }
  }
  return out;
}

/** What a person gives away by copying these documents, or an empty string. */
export function syncConsequence(documents, from, to) {
  const list = new Set(documents);
  const parts = [];
  if (list.has('devices.toml')) parts.push(`devices paired with ${from} get into ${to}`);
  if (list.has('policy.toml')) parts.push(`${to} follows the roles set on ${from}`);
  if (parts.length === 0) return '';
  const text = joinNames(parts);
  return `${text.charAt(0).toUpperCase()}${text.slice(1)}.`;
}

// ── Machines of the fleet (fleet.add) ───────────────────────────────────────────────────────

/** Phones are on a tailnet too, and none of them can run Legion for others. */
export function canJoinFleet(candidate) {
  return Boolean(candidate) && !candidate.already_listed && !/^(android|ios|ipados|tvos)$/i.test(candidate.os || '');
}

/** The name fleet.toml accepts, made from what was typed. */
export function toMachineName(text) {
  return String(text || '')
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, '-')
    .replace(/^[-_]+|-+$/g, '');
}

/** A guess at the name from an address such as me@studio.example. */
export function nameFromAddress(address) {
  const host = String(address || '').trim().split('@').pop().split(/[:/]/)[0];
  if (!host || /^[\d.]+$/.test(host)) return '';
  return toMachineName(host.split('.')[0]);
}

const MAC_RE = /^[0-9a-f]{2}([:-][0-9a-f]{2}){5}$/i;

export function machineProblems({ name, address, mac }, taken = []) {
  const problems = {};
  if (!name) problems.name = 'Give it a name';
  else if (toMachineName(name) !== name) problems.name = 'Use small letters, digits, - and _';
  else if (taken.includes(name)) problems.name = `${name} is already in the fleet`;
  if (!String(address || '').trim()) problems.address = 'Where is it?';
  else if (/\s/.test(address.trim())) problems.address = 'An address has no spaces';
  if (mac && !MAC_RE.test(mac.trim())) problems.mac = 'Looks like 02:00:00:00:00:01';
  return problems;
}

/**
 * Reads what `fleet.list` leaves out of one machine's entry. `simple` is false when the entry uses
 * a form this interface cannot write back whole.
 */
export function readMachineEntry(toml, name) {
  const lines = String(toml || '').split(/\r?\n/);
  const head = /^\s*\[\[?\s*machines\s*\.\s*(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*(\.[^\]]*)?\]\]?\s*(?:#.*)?$/;
  const entry = { found: false, simple: true, keep: {} };
  let inside = false;
  for (const line of lines) {
    if (/^\s*\[/.test(line)) {
      const m = head.exec(line);
      inside = Boolean(m) && (m[1] || m[2] || m[3]) === name;
      if (inside) {
        entry.found = true;
        if (m[4]) entry.simple = false;
      }
      continue;
    }
    if (!inside) continue;
    const kv = /^\s*([\w-]+)\s*=\s*(.*?)\s*$/.exec(line);
    if (!kv) continue;
    const [, key, raw] = kv;
    if (['systems', 'command', 'via'].includes(key)) entry.simple = false;
    if (key === 'program' || key === 'os') {
      const text = /^(?:"([^"\\]*)"|'([^']*)')\s*(?:#.*)?$/.exec(raw);
      if (text) entry.keep[key] = text[1] ?? text[2];
      else entry.simple = false;
    }
  }
  return entry;
}

// ── Who something acts as (policy.toml) ─────────────────────────────────────────────────────

/** A principal's name made from what was typed, such as `token:work-laptop`. */
export function principalFor(kind, name) {
  const tail = String(name || '').toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^-+|-+$/g, '');
  return `${kind}:${tail}`;
}

/**
 * Gives `principal` the role `role` in policy.toml's text and keeps every other byte. Returns the
 * same text when nothing has to change, and null when the file says it in a way this cannot edit.
 */
export function withPrincipalRole(toml, principal, role) {
  const text = String(toml || '');
  if (!/^[\w:.@-]+$/.test(principal) || !/^[\w:.@-]+$/.test(role)) return null;
  if (/^\s*principals\s*=/m.test(text)) return null;
  const eol = text.includes('\r\n') ? '\r\n' : '\n';
  const lines = text.split(/\r?\n/);
  const header = /^\s*\[\s*([^[\]]*(?:"[^"]*"|'[^']*')?[^[\]]*)\]\s*(?:#.*)?$/;
  const own = /^principals\s*\.\s*(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*$/;
  let section = '';
  let insideOwn = false;
  let ownAt = -1;
  for (let i = 0; i < lines.length; i += 1) {
    const h = header.exec(lines[i]);
    if (h) {
      section = h[1].trim();
      const m = own.exec(section);
      insideOwn = Boolean(m) && (m[1] || m[2] || m[3]) === principal;
      if (insideOwn) ownAt = i;
      continue;
    }
    if (/^\s*\[/.test(lines[i])) {
      section = '';
      insideOwn = false;
      continue;
    }
    if (insideOwn) {
      // A paired device owns this name; its role is changed where the device is.
      if (/^\s*device\s*=/.test(lines[i])) return null;
      const r = /^(\s*role\s*=\s*)(?:"([^"]*)"|'([^']*)')(.*)$/.exec(lines[i]);
      if (r) {
        if ((r[2] ?? r[3]) === role) return text;
        lines[i] = `${r[1]}"${role}"${r[4]}`;
        const rest = lines.slice(i + 1);
        const end = rest.findIndex((line) => /^\s*\[/.test(line));
        if ((end < 0 ? rest : rest.slice(0, end)).some((line) => /^\s*device\s*=/.test(line))) return null;
        return lines.join(eol);
      }
    } else if (section === 'principals') {
      const key = /^\s*(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*[.=]/.exec(lines[i]);
      if (key && (key[1] || key[2] || key[3]) === principal) return null;
    }
  }
  if (ownAt >= 0) return null;
  const lead = text === '' || text.endsWith(eol) ? text : `${text}${eol}`;
  return `${lead}${lead ? eol : ''}[principals."${principal}"]${eol}role = "${role}"${eol}`;
}

// ── AI agents ───────────────────────────────────────────────────────────────────────────────

const AGENT_TITLES = {
  claude: 'Claude Code',
  codex: 'Codex',
  antigravity: 'Antigravity',
  opencode: 'OpenCode',
};

export function agentTitle(agent) {
  return AGENT_TITLES[agent] || String(agent || '');
}

// ── Tokens ──────────────────────────────────────────────────────────────────────────────────

export function describeTokenExpiry(token, nowMs = Date.now()) {
  if (token?.expired) return 'Expired';
  if (!token?.expires) return 'Never expires';
  const days = Math.ceil((Date.parse(token.expires) - nowMs) / 86_400_000);
  if (!Number.isFinite(days)) return '';
  if (days <= 0) return 'Expired';
  return days === 1 ? 'Expires tomorrow' : `Expires in ${days} days`;
}

/** What a token may do, unless it stands for a principal of its own and so says nothing new. */
export function describeTokenRights(token) {
  if (token?.principal === 'owner') return 'may do everything';
  return token?.principal && token.principal !== `token:${token.name}` ? `acts as ${token.principal}` : '';
}

// ── History (audit.tail) ────────────────────────────────────────────────────────────────────

const CALL_TITLES = {
  'agent.add': 'Connected an agent',
  'agent.list': 'Looked at the agents',
  'agent.remove': 'Disconnected an agent',
  'audit.tail': 'Read the history',
  'config.list': 'Listed settings files',
  'config.read': 'Read a settings file',
  'config.set_name': 'Named the machine',
  'config.write': 'Changed a settings file',
  'device.endpoint': 'Asked for the address',
  'device.enrol': 'Paired a device',
  'device.invite': 'Invited a device',
  'device.list': 'Looked at paired devices',
  'device.remove': 'Removed a device',
  'device.roles': 'Listed the roles',
  'device.set': 'Changed a device',
  'exec.run': 'Ran a command',
  'ext.define': 'Saved a custom tool',
  'ext.list': 'Listed custom tools',
  'ext.remove': 'Removed a custom tool',
  'ext.show': 'Opened a custom tool',
  'fav.add': 'Added a favourite',
  'fav.list': 'Looked at favourites',
  'fav.remove': 'Removed a favourite',
  'fav.set': 'Changed a favourite',
  'fleet.add': 'Added a machine',
  'fleet.discover': 'Looked for machines',
  'fleet.install': 'Installed Legion',
  'fleet.list': 'Listed the machines',
  'fleet.ping': 'Checked who answers',
  'fleet.remove': 'Removed a machine',
  'fleet.sync': 'Compared shared settings',
  'fs.copy': 'Copied',
  'fs.edit': 'Edited a file',
  'fs.find': 'Searched for files',
  'fs.grep': 'Searched in files',
  'fs.hash': 'Checked a file',
  'fs.list': 'Opened a folder',
  'fs.manifest': 'Compared a folder',
  'fs.mkdir': 'Made a folder',
  'fs.move': 'Moved or renamed',
  'fs.read': 'Read a file',
  'fs.remove': 'Deleted',
  'fs.stat': 'Looked at a file',
  'fs.tags': 'Read music details',
  'fs.thumb': 'Made previews',
  'fs.transfer': 'Sent files',
  'fs.write': 'Wrote a file',
  'job.cancel': 'Stopped a job',
  'job.list': 'Listed the jobs',
  'job.logs': 'Read a job’s output',
  'job.start': 'Started a job',
  'job.status': 'Looked at a job',
  'job.wait': 'Waited for a job',
  'meta.doctor': 'Ran a check-up',
  'meta.init': 'Set up Legion',
  'meta.update': 'Updated Legion',
  'meta.version': 'Asked for the version',
  'meta.whoami': 'Asked what it may do',
  'power.cancel': 'Called off a power action',
  'power.restart': 'Restarted',
  'power.shutdown': 'Shut down',
  'power.sleep': 'Put to sleep',
  'power.status': 'Looked at power',
  'power.switch': 'Switched system',
  'power.wake': 'Woke a machine',
  'power.wol': 'Sent a wake signal',
  'proj.add': 'Added a project',
  'proj.clone': 'Cloned a project',
  'proj.discover': 'Looked for projects',
  'proj.list': 'Listed the projects',
  'proj.pull': 'Pulled a project',
  'proj.remove': 'Removed a project',
  'proj.run': 'Ran a project task',
  'proj.status': 'Looked at projects',
  'svc.list': 'Listed services',
  'svc.logs': 'Read a service’s log',
  'svc.restart': 'Restarted a service',
  'svc.start': 'Started a service',
  'svc.status': 'Looked at a service',
  'svc.stop': 'Stopped a service',
  'sys.info': 'Looked at the machine',
  'sys.kill': 'Stopped a program',
  'sys.procs': 'Looked at programs',
  'token.add': 'Made a token',
  'token.list': 'Looked at tokens',
  'token.remove': 'Removed a token',
  'update.list': 'Listed updates',
  'update.publish': 'Stored an update',
  'update.read': 'Downloaded an update',
};

const CALL_OBJECTS = ['cmd', 'path', 'paths', 'from', 'project', 'name', 'machine', 'agent', 'document', 'pattern', 'id'];

function callTitle(entry) {
  const tool = String(entry?.tool || '');
  if (tool === 'meta.update' && isRehearsal(entry)) return 'Looked for a newer Legion';
  if (tool === 'fleet.sync' && !isRehearsal(entry)) return 'Shared settings';
  return CALL_TITLES[tool] || toolDisplayName(tool);
}

/** One history entry in words: what was done, to what, and by whom. */
export function describeCall(entry) {
  const args = entry?.args && typeof entry.args === 'object' ? entry.args : {};
  let object = '';
  for (const key of CALL_OBJECTS) {
    const value = Array.isArray(args[key]) ? args[key][0] : args[key];
    if (typeof value === 'string' && value) {
      object = value;
      break;
    }
  }
  if (/^ext\./.test(entry?.tool) && typeof args.name === 'string') object = toolDisplayName(args.name);
  if (!object && Array.isArray(args.argv)) object = args.argv.filter((a) => typeof a === 'string').join(' ');
  return {
    title: callTitle(entry),
    object,
    who: describeCaller(entry),
    failed: entry?.outcome !== 'ok',
  };
}

export function describeCaller(entry) {
  if (entry?.device) return entry.device;
  const principal = String(entry?.principal || '');
  if (!principal) return 'Unknown';
  if (principal === 'owner') return 'Owner';
  const [kind, ...rest] = principal.split(':');
  const name = rest.join(':');
  if (!name) return principal;
  return kind === 'agent' ? agentTitle(name) : name;
}

const LOOKING = new Set(
  Object.keys(CALL_TITLES).filter((tool) =>
    /\.(tail|list|read|endpoint|roles|show|discover|ping|find|grep|hash|manifest|stat|tags|thumb|logs|status|wait|doctor|version|whoami|info|procs)$/.test(tool),
  ),
);

/** Whether a call only looked: the interface makes hundreds of those by itself. */
export function isLook(entry, effects = new Map()) {
  if (isRehearsal(entry)) return true;
  // The node notes a settings file twice, as the call and as what the call then did.
  if (entry?.tool === 'config.write.applied') return true;
  const effect = effects.get(entry?.tool);
  if (effect) return effect === 'read' || LOOKING.has(entry.tool);
  return LOOKING.has(entry?.tool);
}

/** A call that only asked what would happen, as this app does before it offers an update. */
function isRehearsal(entry) {
  if (entry?.args?.dry_run === true) return true;
  return entry?.tool === 'fleet.sync' && (entry.args?.direction ?? 'status') === 'status';
}

/**
 * Merges every machine's log, newest first. Calls repeated back to back by the same caller become
 * one row with a count. `show` is `changes`, `failed` or `all`.
 */
export function mergeHistory(logs, { show = 'changes', effects = new Map(), limit = 200 } = {}) {
  const entries = [];
  for (const [machine, log] of logs) {
    for (const entry of log || []) {
      if (show === 'failed' && (entry.outcome === 'ok' || isRehearsal(entry))) continue;
      if (show === 'changes' && isLook(entry, effects)) continue;
      entries.push({ ...entry, machine, at: Date.parse(entry.time) || 0 });
    }
  }
  entries.sort((a, b) => b.at - a.at);
  const rows = [];
  for (const entry of entries) {
    const words = describeCall(entry);
    const key = [entry.machine, entry.tool, entry.outcome, words.who, words.object].join('\n');
    const last = rows[rows.length - 1];
    if (last && last.key === key) {
      last.count += 1;
      last.entries.push(entry);
      continue;
    }
    if (rows.length === limit) break;
    rows.push({ ...words, key, id: `${entry.machine}:${entry.time}:${entry.tool}:${rows.length}`, count: 1, machine: entry.machine, at: entry.at, entries: [entry] });
  }
  return rows;
}

/** Rows under "Today", "Yesterday" and dates. */
export function groupByDay(rows, nowMs = Date.now(), locale = undefined) {
  const dayOf = (ms) => new Date(ms).toDateString();
  const today = dayOf(nowMs);
  const yesterday = dayOf(nowMs - 86_400_000);
  const groups = [];
  for (const row of rows) {
    const day = dayOf(row.at);
    const last = groups[groups.length - 1];
    if (last && last.day === day) {
      last.rows.push(row);
      continue;
    }
    const label =
      day === today
        ? 'Today'
        : day === yesterday
          ? 'Yesterday'
          : new Date(row.at).toLocaleDateString(locale, { weekday: 'long', day: 'numeric', month: 'long' });
    groups.push({ day, label, rows: [row] });
  }
  return groups;
}

export function timeOfDay(ms, locale = undefined) {
  return new Date(ms).toLocaleTimeString(locale, { hour: 'numeric', minute: '2-digit' });
}

// ── Projects (proj.discover) ────────────────────────────────────────────────────────────────

/**
 * Found git folders under the names their projects already have. A project the fleet knows but this
 * machine has no folder for would otherwise come back as a second one called `name-2`.
 */
export function nameFoundProjects(found = [], known = []) {
  const free = known.filter((p) => !p.path);
  return found.map((f) => {
    const folder = String(f.path || '').split(/[\\/]/).filter(Boolean).pop();
    const at = free.findIndex((p) => (p.repo && f.repo ? p.repo === f.repo : p.name === folder));
    return at < 0 ? f : { ...f, name: free.splice(at, 1)[0].name };
  });
}

// ── Custom tools (ext.define) ───────────────────────────────────────────────────────────────

/** The tool name for what was typed: `gpu.free` stays, `Free the GPU` becomes `custom.free_the_gpu`. */
export function toToolName(text) {
  const raw = String(text || '').trim().toLowerCase();
  if (/^[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*$/.test(raw)) return raw;
  const slug = raw.replace(/[^a-z0-9]+/g, '_').replace(/^[_\d]+|_+$/g, '');
  return slug ? `custom.${slug}` : '';
}

/** `custom.free_the_gpu` as a person would write it. */
export function toolDisplayName(name) {
  const tail = String(name || '').startsWith('custom.') ? name.slice('custom.'.length) : String(name || '');
  if (tail.includes('.')) return tail;
  const words = tail.replace(/_/g, ' ');
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** Names of the values a tool asks for, from a comma separated line. */
export function parseAsks(text) {
  const names = String(text || '')
    .split(',')
    .map((part) => part.trim().toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^[_\d]+|_+$/g, ''))
    .filter(Boolean);
  return [...new Set(names)];
}

/** Arguments for ext.define, keeping everything of `shown` the form does not offer. */
export function buildToolDefinition({ name, description, command, effect, asks }, shown = null) {
  const params = {};
  for (const ask of parseAsks(asks)) {
    params[ask] = shown?.params?.[ask] || { type: 'string', required: true };
  }
  const args = { name, description: description.trim(), effect };
  if (shown?.run && command === shown.run.join(' ')) args.run = shown.run;
  else args.cmd = command.trim();
  if (Object.keys(params).length > 0) args.params = params;
  if (shown?.timeout_s) args.timeout_s = shown.timeout_s;
  if (shown?.cwd) args.cwd = shown.cwd;
  if (shown) args.replace = true;
  return args;
}

// ── Search in files (fs.grep) ───────────────────────────────────────────────────────────────

export function escapeRegExp(text) {
  return String(text).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/** Matches grouped by file, in the order they came. */
export function groupMatches(result) {
  const files = new Map();
  for (const match of result?.matches || []) {
    if (!files.has(match.path)) files.set(match.path, []);
    files.get(match.path).push(match);
  }
  return [...files].map(([path, matches]) => ({ path, matches }));
}

/** Splits a line around what was searched for, so the hit can be marked. */
export function splitHits(text, needle) {
  if (!needle) return [{ text, hit: false }];
  const parts = String(text).split(new RegExp(`(${escapeRegExp(needle)})`, 'gi'));
  return parts.filter(Boolean).map((part) => ({ text: part, hit: part.toLowerCase() === needle.toLowerCase() }));
}

/** Drops a line's indent and, when the hit is far along, its start. */
export function trimLine(text, needle, lead = 24) {
  const line = String(text || '').trim();
  const at = line.toLowerCase().indexOf(String(needle || '').toLowerCase());
  return at > lead * 2 ? `…${line.slice(at - lead)}` : line;
}
