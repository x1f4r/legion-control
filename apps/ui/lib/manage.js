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

// ── An answer that was lost ─────────────────────────────────────────────────────────────────

/** Whether `error` leaves open what came of a call: it may have arrived, and its answer did not. */
export const isLost = (error) => ['timeout', 'unreachable'].includes(error?.code) && error.details?.sent !== false;

/** How long a screen waits for what it reads and for what it changes. Every tool gives up before, one that hangs does not. */
export const READ_MS = 45_000;
const CHANGE_MS = 90_000;
/** A download and a setup over SSH take their time. */
export const LONG_MS = 15 * 60_000;

/** Ends the wait for `machine` after `ms`, as if it could not be reached. */
export function within(ms, machine, work, signal = null) {
  const abort = new AbortController();
  signal?.addEventListener('abort', () => abort.abort(), { once: true });
  let timer = null;
  const end = new Promise((_, reject) => {
    timer = setTimeout(() => {
      reject({ code: 'unreachable', message: `${machine} did not answer in time.`, hint: null, machine });
      abort.abort();
    }, ms);
  });
  return Promise.race([work(abort.signal), end]).finally(() => clearTimeout(timer));
}

/** What `tool` says on `machine`, which has to answer in time. `link` can be the capabilities store too. */
export const readFrom = (link, machine, tool, args = {}, { ms = READ_MS, ...options } = {}) =>
  within(ms, machine, (signal) => link.call(tool, args, { ...options, on: machine, signal }), options.signal);

/**
 * Does `work` on `machine`. When its answer is lost, `look` says what came of it: what it finds stands
 * for the answer, false means it was not done, and when it throws nobody can say: the error is `unsure`.
 */
export async function makeSure(machine, work, look, ms = CHANGE_MS) {
  try {
    return await within(ms, machine, work);
  } catch (error) {
    if (!isLost(error)) throw error;
    const found = await within(READ_MS, machine, () => look(error)).catch(() => {
      const message = `${machine} stopped answering, so it is not known whether that worked.`;
      throw { code: 'failed', message, hint: null, machine, unsure: true };
    });
    if (found) return found;
    throw error;
  }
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

/**
 * Splits every machine's checks into findings, worst first. What a machine
 * said before a check that failed does not count.
 */
export function summarizeCheckups(reads) {
  const machines = [];
  let bad = 0;
  let warn = 0;
  for (const [machine, read] of reads) {
    const checks = !read?.error && Array.isArray(read?.value?.checks) ? read.value.checks : null;
    if (!checks) continue;
    const findings = checks
      .filter((c) => checkLevel(c) !== 'ok')
      .sort((a, b) => (checkLevel(a) === checkLevel(b) ? 0 : checkLevel(a) === 'bad' ? -1 : 1));
    bad += findings.filter((c) => checkLevel(c) === 'bad').length;
    warn += findings.filter((c) => checkLevel(c) === 'warn').length;
    machines.push({ machine, findings, checks });
  }
  return { machines, bad, warn, total: bad + warn };
}

// ── Versions (meta.version and a dry run of meta.update) ────────────────────────────────────

/** Where one machine stands: `new`, `current`, `package` (apt or pacman updates it) or `unknown`. */
export function describeUpdate(version, dryRun, error) {
  // What an earlier look found says nothing once a later one failed.
  const found = error ? null : dryRun;
  const current = found?.previous_version || version?.version || '';
  if (found?.installed_version) {
    return found.installed_version === current
      ? { state: 'current', current }
      : { state: 'new', current, next: found.installed_version };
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
  if (some('unknown')) return `Could not look for a newer Legion${rows.every((r) => r.state === 'unknown') ? '' : ' everywhere'}`;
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

/** Lists whose entries are joined when they are copied. Every other document is replaced whole. */
const JOINED = new Set(['devices.toml', 'favorites.toml']);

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
          hash: outcome?.remote_hash || null,
          error: outcome?.error || null,
        }))
        .filter((row) => row.move)
        .map((row) => ({
          ...row,
          move: row.move === 'choose' && JOINED.has(row.document) ? 'join' : row.move,
          text: describeDifference(row, here, machine),
        })),
    }))
    .sort((a, b) => a.machine.localeCompare(b.machine));
  const unreachable = machines.filter(
    (m) => m.rows.length > 0 && m.rows.every((r) => ['unreachable', 'timeout'].includes(r.error?.code)),
  );
  const open = machines.filter((m) => m.rows.length > 0 && !unreachable.includes(m));
  return {
    here,
    machines: open,
    same: machines.filter((m) => m.rows.length === 0).map((m) => m.machine),
    unreachable: unreachable.map((m) => m.machine),
    /** Those of `unreachable` that did answer, but not in time. */
    slow: unreachable.filter((m) => m.rows.some((r) => r.error.code === 'timeout')).map((m) => m.machine),
    open: open.flatMap((m) => m.rows).filter((r) => r.move !== 'failed').length,
    ...readNames(result?.node_names),
  };
}

/**
 * Machines that call themselves something else than the list does. `renames` maps the ones that get
 * the name of the list with the next push to what they are called now; `oddNames` says the others.
 */
function readNames(names) {
  const renames = {};
  const oddNames = new Set();
  for (const [machine, n] of Object.entries(names || {})) {
    if (n.status === 'ambiguous') {
      oddNames.add(`${joinNames([machine, ...(n.other_entries || [])].sort())} answer as one and the same machine.`);
    } else if (n.status === 'name_mismatch') {
      if (n.source === 'host' && n.error?.details?.reason !== 'missing_node_id') renames[machine] = n.reported;
      else oddNames.add(`${machine} calls itself ${n.reported}.`);
    }
  }
  return { renames, oddNames: [...oddNames] };
}

function describeDifference({ status, error }, here, there) {
  if (status === 'changed_here') return `Newer on ${here}`;
  if (status === 'changed_there') return `Newer on ${there}`;
  if (status === 'only_here') return `Not on ${there} yet`;
  if (status === 'only_there') return `Not on ${here} yet`;
  if (status === 'both' || status === 'conflict') return 'Changed on both';
  return error?.message || 'Could not be compared';
}

/**
 * Every copy it takes to make all machines the same, as `{ document, from: [machines], to, seen }`:
 * what is newer elsewhere comes here first, and then also goes to machines that had the same until
 * then (`seen` is false for those). A document that a person has to choose is left out.
 */
export function planSync(sum) {
  const compared = [...sum.machines.map((m) => m.machine), ...sum.same];
  const rowOf = (machine, document) =>
    sum.machines.find((m) => m.machine === machine)?.rows.find((r) => r.document === document) || null;
  const plan = [];
  for (const document of [...new Set(sum.machines.flatMap((m) => m.rows.map((r) => r.document)))].sort()) {
    const joined = JOINED.has(document);
    const from = compared.filter((m) => ['get', 'join'].includes(rowOf(m, document)?.move));
    // Two newer copies that are not the same: taking both would lose one.
    if (!joined && new Set(from.map((m) => rowOf(m, document).hash || m)).size > 1) continue;
    if (from.length) plan.push({ document, from: joined ? from : from.slice(0, 1), to: sum.here, seen: true });
    for (const to of compared) {
      const move = rowOf(to, document)?.move;
      if (move === 'choose' || move === 'failed') continue;
      const own = move === 'send' || move === 'join' ? [sum.here] : [];
      const passed = from.filter((m) => m !== to);
      const sources = joined ? [...own, ...passed] : from.length ? (from.includes(to) ? [] : passed.slice(0, 1)) : own;
      if (sources.length) plan.push({ document, from: sources, to, seen: Boolean(move) });
    }
  }
  return plan;
}

/**
 * What of a plan is sent, as `{ machine, documents }`, once its first half came here (`said`) and
 * everything was compared again (`now`). A copy made from one that did not come would be another one
 * than was agreed to, so it is not sent, and what failed says so. What turned up since, and a machine
 * that would get a name nobody was told about, waits for the next time.
 */
export function agreedSends(plan, before, now, said = []) {
  for (const failed of said.filter((r) => r.bad && r.document)) {
    const rests = (c) => c.document === failed.document && c.from.includes(failed.from);
    failed.on = [...new Set([...failed.on, ...plan.filter(rests).map((c) => c.to)])];
    plan = plan.filter((c) => !rests(c));
  }
  return now.machines
    .filter(({ machine }) => !now.renames[machine] || now.renames[machine] === before.renames[machine])
    .map(({ machine, rows }) => ({
      machine,
      documents: rows
        .filter((r) => ['send', 'join'].includes(r.move) && plan.some((c) => c.to === machine && c.document === r.document))
        .map((r) => r.document),
    }))
    .filter((s) => s.documents.length > 0);
}

/** The copies that settle one row: one way, or both ways for lists that are joined. */
export function planRow(sum, machine, { document, move }) {
  const get = { document, from: [machine], to: sum.here, seen: true };
  const send = { document, from: [sum.here], to: machine, seen: true };
  return move === 'join' ? [get, send] : move === 'get' ? [get] : [send];
}

/**
 * What a person agrees to with these copies: who gets in where, whose roles count where, which
 * commands can run where, and which machine gets another name. Empty when it is none of these.
 */
export function describePlan(plan, sum) {
  const lines = [];
  function say(copies, words) {
    const receivers = new Map();
    for (const { from, to } of copies) {
      for (const machine of from) receivers.set(machine, [...new Set([...(receivers.get(machine) || []), to])]);
    }
    for (const [from, to] of receivers) lines.push(words(from, joinNames(to), to.length > 1));
  }
  const of = (document) => plan.filter((c) => c.document === document);
  say(of('devices.toml'), (from, to) => `Every device paired with ${from} gets the same access to ${to}.`);
  if (lines.length) lines.push('A device that was removed on one of them is removed on all.');
  say(of('policy.toml'), (from, to, many) => `${to} ${many ? 'follow' : 'follows'} the roles set on ${from}.`);
  for (const document of new Set(plan.map((c) => c.document))) {
    const title = documentTitle(document);
    if (document.startsWith('tools.d/')) {
      say(of(document), (from, to) => `${title} from ${from} can then run on ${to}.`);
    } else if (!['devices.toml', 'policy.toml'].includes(document)) {
      // The screen does not show these machines as different, so they are named here.
      say(of(document).filter((c) => !c.seen), (from, to) => `${title} from ${from} also go to ${to}.`);
    }
  }
  for (const [machine, name] of Object.entries(sum.renames)) {
    if (plan.some((c) => c.to === machine)) lines.push(describeRename(name, machine));
  }
  return lines;
}

export function describeRename(name, machine) {
  return `${name} is renamed to ${machine}, its name in your list.`;
}

/** The fleet.sync call that carries documents one way. */
export function syncArgs(machine, documents, move, { force = false } = {}) {
  const args =
    move === 'get'
      ? { direction: 'pull', from: machine, documents }
      : { direction: 'push', machines: [machine], documents };
  return force ? { ...args, force: true } : args;
}

/** A copy of `document` from one machine that did not get to those in `on`. */
export function failedCopy(document, from, on, error) {
  return { bad: true, document, from, on: [on], error };
}

/**
 * What a push or pull has to say: copies that did not get there (see `failedCopy`), and as
 * `{ bad, title, error, hint }` names, machines with a new name, and warnings.
 */
export function readCopies(result) {
  const out = [];
  for (const [machine, documents] of Object.entries(result?.results || {})) {
    const [from, on] = result.direction === 'pull' ? [machine, result.node] : [result.node, machine];
    for (const [document, outcome] of Object.entries(documents || {})) {
      if (!['pushed', 'pulled', 'same'].includes(outcome?.status)) {
        const message = outcome?.status === 'conflict' ? 'It changed on both machines.' : outcome?.detail;
        const error = outcome?.error || { code: 'failed', message: message || 'It could not be copied.', machine };
        out.push({ ...failedCopy(document, from, on, error), partly: outcome?.status === 'partial' });
      } else if (outcome.warnings?.length) {
        out.push({ title: `${documentTitle(document)} on ${on}`, hint: outcome.warnings.join(' ') });
      }
    }
  }
  if (result?.direction !== 'push') return out;
  for (const [machine, n] of Object.entries(result?.node_names || {})) {
    if (n.status === 'set') {
      const left = (n.conflicts || []).map((c) => c.project || c.old_path);
      out.push({
        title: `${n.reported} is now called ${machine}`,
        hint: left.length ? `These still have the old name: ${joinNames(left)}.` : null,
      });
    } else if (n.source === 'host') {
      out.push({
        bad: true,
        title: `${machine} is still called ${n.reported}`,
        error: n.error || { code: 'failed', message: n.detail || 'It could not be renamed.', machine },
      });
    }
  }
  return out;
}

/**
 * What `said` comes to once everything was compared again (`now`, or null when that failed): a copy
 * that is there after all did not fail, and one nobody could ask about may be there.
 */
export function settleCopies(said, now) {
  const isKnown = (machine) => Boolean(now) && !now.unreachable.includes(machine);
  /** Whether nothing of `document` is left to copy this way between this machine and `machine`. */
  const isDone = (machine, document, move) =>
    isKnown(machine) &&
    [undefined, move].includes(now.machines.find((m) => m.machine === machine)?.rows.find((r) => r.document === document)?.move);
  return said.flatMap((r) => {
    if (!r.document) return [r];
    const on = r.on.filter((m) => !isDone(r.from, r.document, 'send') || !isDone(m, r.document, 'get'));
    if (!on.length) return [];
    const open = isLost(r.error) && ![r.from, ...on].every(isKnown);
    const what = `${documentTitle(r.document)} from ${r.from}`;
    return [{ ...r, title: `${what} ${open ? 'may not have reached' : r.partly ? 'did not all reach' : 'did not reach'} ${joinNames(on)}` }];
  });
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

/**
 * Where policy.toml's lines name `principal`: `{ at, role }`, `{ odd: true }` when they do so in a
 * way this cannot edit, or null. A paired device owns its name, and its role is changed there.
 */
function findPrincipal(lines, principal) {
  const header = /^\s*\[\s*([^[\]]*(?:"[^"]*"|'[^']*')?[^[\]]*)\]\s*(?:#.*)?$/;
  const own = /^principals\s*\.\s*(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*$/;
  let section = '';
  let inside = false;
  let found = null;
  for (let at = 0; at < lines.length; at += 1) {
    const line = lines[at];
    if (/^\s*principals\s*=/.test(line)) return { odd: true };
    if (/^\s*\[/.test(line)) {
      section = header.exec(line)?.[1].trim() || '';
      const m = own.exec(section);
      inside = Boolean(m) && (m[1] || m[2] || m[3]) === principal;
      if (inside) found = { odd: true };
    } else if (inside) {
      if (/^\s*device\s*=/.test(line)) return { odd: true };
      const r = /^\s*role\s*=\s*(?:"([^"]*)"|'([^']*)')/.exec(line);
      if (r) found = { at, role: r[1] ?? r[2] };
    } else if (section === 'principals') {
      const key = /^\s*(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*[.=]/.exec(line);
      if (key && (key[1] || key[2] || key[3]) === principal) return { odd: true };
    }
  }
  return found;
}

/** The role policy.toml's text gives `principal`: null when it does not name it, `''` when in an odd way. */
export function principalRole(toml, principal) {
  const found = findPrincipal(String(toml || '').split(/\r?\n/), principal);
  return found ? found.role || '' : null;
}

/**
 * Gives `principal` the role `role` in policy.toml's text and keeps every other byte. Returns the
 * same text when nothing has to change, and null when the file says it in a way this cannot edit.
 */
export function withPrincipalRole(toml, principal, role) {
  const text = String(toml || '');
  if (!/^[\w:.@-]+$/.test(principal) || !/^[\w:.@-]+$/.test(role)) return null;
  const eol = text.includes('\r\n') ? '\r\n' : '\n';
  const lines = text.split(/\r?\n/);
  const found = findPrincipal(lines, principal);
  if (found?.odd) return null;
  if (found) {
    if (found.role === role) return text;
    lines[found.at] = lines[found.at].replace(/=\s*(?:"[^"]*"|'[^']*')/, (was) => `${/^=\s*/.exec(was)[0]}"${role}"`);
    return lines.join(eol);
  }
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
  const at = Date.parse(token.expires);
  if (!Number.isFinite(at)) return '';
  if (at <= nowMs) return 'Expired';
  const days = Math.round((new Date(at).setHours(0, 0, 0, 0) - new Date(nowMs).setHours(0, 0, 0, 0)) / 86_400_000);
  return days === 0 ? 'Expires today' : days === 1 ? 'Expires tomorrow' : `Expires in ${days} days`;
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
    rows.push({ ...words, key, id: `${entry.time}\n${key}`, count: 1, machine: entry.machine, at: entry.at, entries: [entry] });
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

/** A command saved as separate words, as one line that a shell takes apart into the same words. */
export function toCommandLine(run) {
  return run.map((word) => (/^([\w@%+=:,./-]+|[A-Z]:[\w.\\-]+)$/i.test(word) ? word : `'${word.replaceAll("'", "'\\''")}'`)).join(' ');
}

/** Arguments for ext.define, keeping everything of `shown` the form does not offer. */
export function buildToolDefinition({ name, description, command, effect, asks }, shown = null) {
  const params = {};
  for (const ask of parseAsks(asks)) {
    params[ask] = shown?.params?.[ask] || { type: 'string', required: true };
  }
  const args = { name, description: description.trim(), effect };
  if (shown?.run && command === toCommandLine(shown.run)) args.run = shown.run;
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
