// HTTP link: talks to /v1/* on the origin that served the page, with a bearer token.

import { marksContentUnsupported } from '../lib/errors.js';
import { watchFiles } from '../lib/file-drop.js';
import { createBrowserImmersive } from '../lib/immersive-browser.js';
import { isFanOut } from '../lib/result.js';
import { createSseParser } from '../lib/sse.js';
import { askToNotify, forgetInterface, guardUnload, keepInterface, notifyUploadsEnded } from './browser-door.js';
import { createIncoming } from './incoming.js';
import { createUploads, pickFiles } from './uploads.js';

const TOKEN_KEY = 'legion.token';
const DOOR_KEY = 'legion.door';
const DEFAULT_NETWORK_RETRY_DELAY_MS = 150;
// How long the door may take to say who is signed in: where something is known to show without it,
// and where nothing is. A machine that is switched off refuses nothing, and the browser waits minutes.
const KNOWN_TIMEOUT_MS = 6_000;
const START_TIMEOUT_MS = 20_000;
// What a proxy such as Tailscale Serve answers while `legion serve` is not running.
const DOOR_IS_DOWN = new Set([502, 503, 504]);

// Built-in read-only tools that are safe to retry once if the browser aborts an in-flight
// localhost fetch during a host network-interface change (e.g. VPN connect, Wi-Fi switch, or
// Docker bridge teardown -> Chromium `net::ERR_NETWORK_CHANGED`). Mutating tools (`write`,
// `exec`, `destroy`, `power`, mutating `admin`) are intentionally excluded because a dropped
// fetch does not prove the local door did not already receive and start the call.
const SAFE_RETRY_TOOLS = new Set([
  'agent.list',
  'audit.tail',
  'config.list',
  'config.read',
  'device.endpoint',
  'device.list',
  'device.roles',
  'ext.list',
  'ext.show',
  'fav.list',
  'fleet.discover',
  'fleet.list',
  'fleet.ping',
  'fs.find',
  'fs.grep',
  'fs.hash',
  'fs.list',
  'fs.manifest',
  'fs.read',
  'fs.stat',
  'fs.tags',
  'fs.thumb',
  'job.list',
  'job.logs',
  'job.status',
  'job.wait',
  'meta.doctor',
  'meta.version',
  'meta.whoami',
  'power.status',
  'proj.discover',
  'proj.list',
  'proj.status',
  'svc.list',
  'svc.logs',
  'svc.status',
  'sys.info',
  'sys.procs',
  'token.list',
  'update.list',
  'update.read',
]);

function makeAbortError() {
  const err = new Error('The request was aborted.');
  err.name = 'AbortError';
  return err;
}

function isTransientFetchError(err, signal) {
  if (signal?.aborted || !err || err.name === 'AbortError') return false;
  if (err instanceof TypeError) return true;
  const msg = typeof err.message === 'string' ? err.message : '';
  return /err_network_changed|network.?changed|failed to fetch|load failed|networkerror/i.test(msg);
}

/** Whether the caller gave a call up. Some browsers say so too when its time limit ran out. */
const isGivenUp = (err, signal) => err?.name === 'AbortError' && signal?.reason?.name !== 'TimeoutError';

function waitAbortable(ms, signal) {
  if (signal?.aborted) return Promise.reject(makeAbortError());
  if (!Number.isFinite(ms) || ms <= 0) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(makeAbortError());
    };
    const timer = setTimeout(() => {
      if (signal) signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    if (signal) signal.addEventListener('abort', onAbort, { once: true });
  });
}

/**
 * An error's `details` without what only a client's own router may say: that the request was never
 * sent (`sent`), or that the client refused it because the machine takes only sealed sessions
 * (`reason: 'seal_required'` with its `cause`). This client opens no sealed sessions, so nothing
 * the server answers is its own refusal, whichever machine wrote it.
 */
function withoutClientClaims(details) {
  if (!details || typeof details !== 'object' || Array.isArray(details)) return null;
  const { sent: _sent, ...kept } = details;
  if (kept.reason === 'seal_required') {
    delete kept.reason;
    delete kept.cause;
  }
  return Object.keys(kept).length > 0 ? kept : null;
}

/** A fan-out answer with every machine's error read as `withoutClientClaims` reads one. */
function fanOutFromServer(value) {
  if (!isFanOut(value)) return value;
  const results = {};
  for (const [machine, entry] of Object.entries(value.results)) {
    const error = entry?.error;
    results[machine] =
      error && typeof error === 'object' && 'details' in error
        ? { ...entry, error: { ...error, details: withoutClientClaims(error.details) } }
        : entry;
  }
  return { results };
}

// A browser copies a long text piece by piece to its network process, and hands a Blob over whole:
// a 3.7 MB call took Chromium 93 ms as text and 13 ms as a Blob.
const LONG_TEXT = 256 * 1024;

function requestBody(value) {
  const text = JSON.stringify(value);
  return text.length > LONG_TEXT ? new Blob([text]) : text;
}

function toError(body, status) {
  if (body && typeof body === 'object' && typeof body.message === 'string') {
    return {
      code: body.code || (status === 401 ? 'denied' : 'failed'),
      message: body.message,
      hint: body.hint || null,
      machine: body.machine || null,
      details: withoutClientClaims(body.details),
      status: status || null,
    };
  }
  return {
    code: status === 401 ? 'denied' : 'failed',
    message: status ? `The server answered with status ${status}.` : 'The request failed.',
    hint: null,
    machine: null,
    details: null,
    status: status || null,
  };
}

/**
 * The JSON of an answer, or null for an error that carries none. A success that broke off says as
 * little about what happened as an answer that never came.
 */
async function readAnswer(res, signal) {
  try {
    return await res.json();
  } catch (err) {
    if (isGivenUp(err, signal)) {
      throw { code: 'cancelled', message: 'The call was cancelled.', hint: null, machine: null };
    }
    if (!res.ok) return null;
    throw { code: 'unreachable', message: 'The answer did not arrive whole.', hint: 'Try again.', machine: null };
  }
}

function readToken() {
  try {
    return localStorage.getItem(TOKEN_KEY) || '';
  } catch {
    return '';
  }
}

function writeToken(token) {
  try {
    if (token) localStorage.setItem(TOKEN_KEY, token);
    else localStorage.removeItem(TOKEN_KEY);
  } catch {
    // Ignore storage failures.
  }
}

/** Who this browser was last connected as, without the token, for starting while the machine is away. */
function readLastNode() {
  try {
    const node = JSON.parse(localStorage.getItem(DOOR_KEY));
    return typeof node?.node === 'string' && node.node ? node : null;
  } catch {
    return null;
  }
}

function writeLastNode(node) {
  try {
    if (node) localStorage.setItem(DOOR_KEY, JSON.stringify(node));
    else localStorage.removeItem(DOOR_KEY);
  } catch {
    // Ignore storage failures.
  }
}

const CAPABILITY_TOOLS = new Set(['meta.version', 'meta.whoami', 'meta.tools']);

export function createHttpLink({ retryDelayMs = DEFAULT_NETWORK_RETRY_DELAY_MS } = {}) {
  let token = readToken();
  // Counts sign-ins and sign-outs, so that an earlier sign-in answered late is not taken.
  let signIns = 0;
  let doorSupportsContent = false;
  let localNodeName = '';
  let localNodeBuild = '';
  let cachedLocalTools = null;
  const unsupportedContentMachines = new Set();
  const contentSupportListeners = new Set();

  function isSafeToRetryTool(tool) {
    if (typeof tool !== 'string' || !tool) return false;
    if (SAFE_RETRY_TOOLS.has(tool)) return true;
    return Array.isArray(cachedLocalTools) && cachedLocalTools.some((t) => t?.name === tool && t?.effect === 'read');
  }

  async function fetchOnceOrRetry(url, init, { retry = true } = {}) {
    const signal = init?.signal;
    try {
      return await fetch(url, init);
    } catch (err) {
      if (!retry || !isTransientFetchError(err, signal)) {
        throw err;
      }
      await waitAbortable(retryDelayMs, signal);
      return await fetch(url, init);
    }
  }

  // Baseline v1 argument schemas used only when inspecting a remote machine over HTTP whose
  // build differs from the HTTP door's own node (since GET /v1/tools only serves the local door).
  const REMOTE_V1_PROPS = {
    'fs.list': { path: {}, depth: {}, hidden: {}, limit: {} },
    'fs.read': { path: {}, offset: {}, length: {}, encoding: {} },
    'fs.find': { path: {}, glob: {}, kind: {}, max_depth: {}, limit: {}, ignore: {}, cross_filesystems: {} },
    'fs.stat': { path: {} },
    'fs.hash': { path: {} },
    'fs.mkdir': { path: {}, parents: {} },
    'fs.copy': { from: {}, to: {}, overwrite: {}, recursive: {} },
    'fs.move': { from: {}, to: {}, overwrite: {} },
    'fs.remove': { path: {}, recursive: {}, dry_run: {} },
    'fs.transfer': { from: {}, to: {}, delete: {}, checksum: {}, exclude: {}, dry_run: {} },
    'fs.write': { path: {}, content: {}, encoding: {}, mode: {}, expect_hash: {}, parents: {}, unix_mode: {} },
    'fs.edit': { path: {}, old: {}, new: {}, all: {}, expect_hash: {} },
  };

  function machineKey(machine) {
    return typeof machine === 'string' ? machine.trim() : '';
  }

  function notifyContentSupport() {
    for (const listener of contentSupportListeners) {
      try {
        listener();
      } catch {
        // Keep notifying remaining listeners.
      }
    }
  }

  function markContentUnsupported(machine) {
    const key = machineKey(machine);
    if (!key) {
      if (doorSupportsContent) {
        doorSupportsContent = false;
        notifyContentSupport();
      }
      return;
    }
    if (!unsupportedContentMachines.has(key)) {
      unsupportedContentMachines.add(key);
      notifyContentSupport();
    }
  }

  function clearContentUnsupported(machines) {
    let changed = false;
    for (const machine of machines) {
      const key = machineKey(machine);
      if (key && unsupportedContentMachines.delete(key)) {
        changed = true;
      }
    }
    if (changed) notifyContentSupport();
  }

  function noteCapabilityContact(tool, targetOn, result) {
    if (!CAPABILITY_TOOLS.has(tool) || !result || typeof result !== 'object') return;
    if (isFanOut(result)) {
      const refreshed = [];
      for (const [name, entry] of Object.entries(result.results || {})) {
        if (entry && typeof entry === 'object' && entry.ok && !entry.error) {
          refreshed.push(name);
          if (typeof entry.ok.node === 'string') refreshed.push(entry.ok.node);
        }
      }
      if (refreshed.length > 0) clearContentUnsupported(refreshed);
      return;
    }

    const onKey = machineKey(targetOn);
    const nodeKey = machineKey(result.node);
    if (tool === 'meta.whoami' && !onKey && nodeKey) {
      localNodeName = nodeKey;
    }
    const refreshed = [];
    if (onKey && onKey !== 'all') refreshed.push(onKey);
    if (nodeKey) refreshed.push(nodeKey);
    if (!onKey && localNodeName) refreshed.push(localNodeName);
    if (refreshed.length > 0) clearContentUnsupported(refreshed);
  }

  function supportsContentFor(machine) {
    if (!doorSupportsContent) return false;
    const key = machineKey(machine);
    return !key || !unsupportedContentMachines.has(key);
  }

  function onContentSupportChange(listener) {
    if (typeof listener !== 'function') return () => {};
    contentSupportListeners.add(listener);
    return () => {
      contentSupportListeners.delete(listener);
    };
  }

  async function fetchHealth(signal) {
    try {
      const res = await fetchOnceOrRetry('/v1/health', {
        headers: { Accept: 'application/json' },
        signal,
      });
      if (!res.ok) return null;
      const health = await res.json();
      const nodeName = machineKey(health?.node);
      if (nodeName) localNodeName = nodeName;
      const prev = doorSupportsContent;
      const next = health?.content === true;
      let changed = next !== prev;
      doorSupportsContent = next;
      if (next) {
        if (!prev && unsupportedContentMachines.size > 0) {
          unsupportedContentMachines.clear();
          changed = true;
        } else if (localNodeName && unsupportedContentMachines.delete(localNodeName)) {
          changed = true;
        }
      }
      if (changed) notifyContentSupport();
      return health;
    } catch {
      return null;
    }
  }

  const call = (tool, args, options) => callAs(token || readToken(), tool, args, options);

  async function callAs(bearer, tool, args = {}, options = {}) {
    const { on, onEvent, signal } = options || {};
    if (!bearer) {
      throw {
        code: 'denied',
        message: 'This browser does not have a token yet.',
        hint: 'Enter a token made with legion token.add.',
        machine: null,
        status: 401,
      };
    }

    const body = { tool, args: args && typeof args === 'object' ? args : {} };
    if (on !== undefined && on !== null && on !== '') {
      body.on = on;
    }

    const wantStream = typeof onEvent === 'function';
    let res;
    try {
      res = await fetchOnceOrRetry(
        '/v1/call',
        {
          method: 'POST',
          headers: {
            Authorization: `Bearer ${bearer}`,
            'Content-Type': 'application/json',
            Accept: wantStream ? 'text/event-stream' : 'application/json',
          },
          body: requestBody(body),
          signal,
        },
        { retry: isSafeToRetryTool(tool) },
      );
    } catch (err) {
      if (isGivenUp(err, signal)) {
        throw {
          code: 'cancelled',
          message: 'The call was cancelled.',
          hint: null,
          machine: null,
        };
      }
      throw {
        code: 'unreachable',
        message: 'Could not reach the server.',
        hint: 'Check that legion serve is running and reachable from this browser.',
        machine: null,
      };
    }

    const contentType = (res.headers.get('content-type') || '').toLowerCase();
    if (wantStream && res.ok && contentType.startsWith('text/event-stream') && res.body) {
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let settled = false;
      let outcome = null;
      let failure = null;

      const parser = createSseParser((frame) => {
        if (frame.event === 'event') {
          try {
            onEvent(frame.data);
          } catch {
            // Keep reading stream even if a UI callback throws.
          }
        } else if (frame.event === 'result') {
          settled = true;
          outcome = fanOutFromServer(frame.data);
        } else if (frame.event === 'error') {
          settled = true;
          if (isFanOut(frame.data)) {
            outcome = fanOutFromServer(frame.data);
          } else {
            failure = toError(frame.data, res.status);
          }
        }
      });

      try {
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          parser.push(decoder.decode(value, { stream: true }));
        }
        parser.push(decoder.decode());
        parser.finish();
      } catch (err) {
        try {
          await reader.cancel();
        } catch {
          // Ignore cancel error.
        }
        if (err && err.name === 'AbortError') {
          throw {
            code: 'cancelled',
            message: 'The call was cancelled.',
            hint: null,
            machine: null,
          };
        }
        throw {
          code: 'unreachable',
          message: 'The event stream ended unexpectedly.',
          hint: null,
          machine: null,
        };
      }

      if (failure) throw failure;
      if (settled) {
        noteCapabilityContact(tool, on, outcome);
        return outcome;
      }
      throw {
        code: 'internal',
        message: 'The server closed the stream without a final result.',
        hint: null,
        machine: null,
      };
    }

    const parsed = await readAnswer(res, signal);

    if (res.ok || isFanOut(parsed)) {
      const answer = fanOutFromServer(parsed);
      noteCapabilityContact(tool, on, answer);
      return answer;
    }
    if (!parsed && DOOR_IS_DOWN.has(res.status)) {
      throw {
        code: 'unreachable',
        message: 'Could not reach the server.',
        hint: 'Check that legion serve is running.',
        machine: null,
      };
    }
    throw toError(parsed, res.status);
  }

  async function fetchLocalTools() {
    const current = token || readToken();
    if (!current) {
      throw {
        code: 'denied',
        message: 'This browser does not have a token yet.',
        hint: null,
        machine: null,
        status: 401,
      };
    }
    const signal = AbortSignal.timeout(START_TIMEOUT_MS);
    let res;
    try {
      res = await fetchOnceOrRetry('/v1/tools?all=1', {
        headers: {
          Authorization: `Bearer ${current}`,
          Accept: 'application/json',
        },
        signal,
      });
    } catch {
      throw {
        code: 'unreachable',
        message: 'Could not reach the server.',
        hint: null,
        machine: null,
      };
    }
    const parsed = await readAnswer(res, signal);
    if (!res.ok) throw toError(parsed, res.status);
    if (localNodeName) clearContentUnsupported([localNodeName]);
    const list = Array.isArray(parsed?.tools) ? parsed.tools : [];
    if (current === (token || readToken())) cachedLocalTools = list;
    return list;
  }

  async function tools(options = {}) {
    const target = typeof options?.on === 'string' ? options.on.trim() : '';
    if (!target || !localNodeName || target === localNodeName) {
      return fetchLocalTools();
    }
    // Remote machine through the HTTP door: GET /v1/tools only describes the local door node.
    // Ask the target machine directly via `meta.whoami` and `meta.version` so we never attribute
    // the local door's newer schemas to an older remote machine.
    const [whoami, ver, localList] = await Promise.all([
      call('meta.whoami', {}, { on: target }),
      call('meta.version', {}, { on: target }).catch(() => null),
      cachedLocalTools ? Promise.resolve(cachedLocalTools) : fetchLocalTools().catch(() => []),
    ]);
    const remoteNames = Array.isArray(whoami?.tools) ? whoami.tools : [];
    const localMap = new Map((localList || []).map((t) => [t.name, t]));
    const sameBuild = Boolean(localNodeBuild && ver?.build && ver.build === localNodeBuild);

    const resolved = remoteNames.map((name) => {
      if (sameBuild && localMap.has(name)) {
        return localMap.get(name);
      }
      const baselineProps = REMOTE_V1_PROPS[name];
      if (baselineProps) {
        return {
          name,
          effect: localMap.get(name)?.effect || 'read',
          description: localMap.get(name)?.description || '',
          input_schema: { type: 'object', properties: { ...baselineProps } },
        };
      }
      if (localMap.has(name)) {
        // Tool is present on the remote machine and not a known version-extended file tool.
        return localMap.get(name);
      }
      return {
        name,
        effect: 'read',
        description: '',
        input_schema: { type: 'object', properties: {} },
      };
    });
    if (!sameBuild) {
      resolved.schemaComplete = false;
    }
    return resolved;
  }

  async function state() {
    const bearer = token || readToken();
    const answer = await connect(bearer);
    // Who was signed in when this was asked may not be any more.
    return bearer === (token || readToken()) ? answer : state();
  }

  /** Who `bearer` is here. Only the token this browser holds may stand on what was known of it. */
  async function connect(bearer) {
    const isHeld = () => bearer === (token || readToken());
    const signal = AbortSignal.timeout(isHeld() && readLastNode() ? KNOWN_TIMEOUT_MS : START_TIMEOUT_MS);
    const asked = fetchHealth(signal);
    if (!bearer) {
      return { ready: false, nodes: [], needs: 'token', health: await asked };
    }
    const calls = Promise.all([
      callAs(bearer, 'meta.whoami', {}, { signal }),
      callAs(bearer, 'meta.version', {}, { signal }).catch(() => null),
    ]);
    calls.catch(() => {});
    const health = await asked;
    try {
      const [whoami, version] = await calls;
      const resolvedNode = whoami.node || health?.node || 'node';
      localNodeName = resolvedNode;
      localNodeBuild = version?.build ? String(version.build) : '';
      const node = {
        node: resolvedNode,
        principal: whoami.principal,
        role: whoami.role,
        via: 'http',
        origin: window.location.origin,
        version: version?.version || health?.version || '',
        build: version?.build || null,
        protocol: version?.protocol ?? 1,
        whoami,
        reachable: true,
      };
      // Not when the person forgot this browser while the machine was answering.
      if (isHeld()) keep(node);
      return { ready: true, needs: null, health, nodes: [node] };
    } catch (err) {
      const last = err?.code === 'unreachable' && isHeld() ? readLastNode() : null;
      if (last) {
        localNodeName = last.node;
        localNodeBuild = last.build ? String(last.build) : '';
        return { ready: true, needs: null, health, nodes: [{ ...last, reachable: false }] };
      }
      if (err?.status === 401 && isHeld()) writeLastNode(null);
      return { ready: false, nodes: [], needs: 'token', health, error: err };
    }
  }

  function keep(node) {
    writeLastNode(node);
    keepInterface();
  }

  async function setToken(nextToken) {
    const trimmed = String(nextToken || '').trim();
    if (!trimmed) {
      throw {
        code: 'invalid_args',
        message: 'Enter a bearer token first.',
        hint: 'Create one on the node with legion token.add.',
        machine: null,
      };
    }
    const mine = (signIns += 1);
    const nextState = await connect(trimmed);
    if (!nextState.ready) {
      throw (
        nextState.error || {
          code: 'denied',
          message: 'That token was refused by the server.',
          hint: 'Check the token and try again.',
          machine: null,
        }
      );
    }
    if (mine !== signIns) {
      throw { code: 'cancelled', message: 'This sign-in was stopped.', hint: 'Enter the token again.', machine: null };
    }
    const previous = token || readToken();
    if (trimmed !== previous) {
      if (previous) dropWork();
      token = trimmed;
      writeToken(trimmed);
      keep(nextState.nodes[0]);
    }
    return nextState;
  }

  /** Files someone chose are never sent in the name of whoever signs in next. */
  function dropWork() {
    uploads.clear();
    incoming.clear();
    cachedLocalTools = null;
  }

  async function forget() {
    signIns += 1;
    dropWork();
    token = '';
    writeToken('');
    writeLastNode(null);
    await forgetInterface();
    if (unsupportedContentMachines.size > 0) {
      unsupportedContentMachines.clear();
      notifyContentSupport();
    }
  }

  async function contentUrl(options = {}) {
    const { machine, path, download = false, signal } = options || {};
    const current = token || readToken();
    if (!current) {
      throw {
        code: 'denied',
        message: 'This browser does not have a token yet.',
        hint: 'Enter a token made with legion token.add.',
        machine: null,
        status: 401,
      };
    }
    if (typeof path !== 'string' || path.trim() === '') {
      throw {
        code: 'invalid_args',
        message: 'Choose a file path first.',
        hint: null,
        machine: machine || null,
      };
    }

    const body = { path };
    if (machine !== undefined && machine !== null && machine !== '') {
      body.on = machine;
    }

    let res;
    try {
      res = await fetchOnceOrRetry('/v1/content', {
        method: 'POST',
        headers: {
          Authorization: `Bearer ${current}`,
          'Content-Type': 'application/json',
          Accept: 'application/json',
        },
        body: JSON.stringify(body),
        signal,
      });
    } catch (err) {
      if (err && err.name === 'AbortError') {
        throw {
          code: 'cancelled',
          message: 'The request was cancelled.',
          hint: null,
          machine: machine || null,
        };
      }
      throw {
        code: 'unreachable',
        message: 'Could not reach the server.',
        hint: 'Check that legion serve is running and reachable from this browser.',
        machine: machine || null,
      };
    }

    const parsed = await readAnswer(res);
    if (!res.ok) {
      const err = toError(parsed, res.status);
      if (marksContentUnsupported(err)) {
        // Only the machine asked: an error can name another machine (a relay, or whatever a
        // relay claims), and that says nothing about what this machine serves.
        markContentUnsupported(machine);
      }
      throw err;
    }

    let url = typeof parsed?.url === 'string' ? parsed.url : '';
    if (!url) {
      throw {
        code: 'internal',
        message: 'The server returned no content address.',
        hint: null,
        machine: machine || null,
      };
    }
    {
      let changed = false;
      if (!doorSupportsContent) {
        doorSupportsContent = true;
        changed = true;
      }
      const target = machineKey(machine) || localNodeName;
      if (target && unsupportedContentMachines.delete(target)) {
        changed = true;
      }
      if (changed) notifyContentSupport();
    }
    if (download) {
      url += url.includes('?') ? '&download=1' : '?download=1';
    }
    return {
      url,
      expires_in: typeof parsed.expires_in === 'number' ? parsed.expires_in : null,
    };
  }

  let browserDownloadSeq = 1;

  /**
   * Non-blocking browser download using a ticketed `?download=1` content address.
   */
  async function download({ machine, path, name } = {}) {
    const id = `browser-dl-${browserDownloadSeq++}`;
    const res = await contentUrl({ machine, path, download: true });
    if (res?.url && typeof document !== 'undefined') {
      const a = document.createElement('a');
      a.href = res.url;
      a.download = name || '';
      a.rel = 'noopener noreferrer';
      document.body.appendChild(a);
      a.click();
      a.remove();
    }
    return { id };
  }

  const browserImmersive = createBrowserImmersive();

  const uploads = createUploads({
    connection() {
      const bearer = token || readToken();
      return (...args) => callAs(bearer, ...args);
    },
    async pick(options) {
      const files = await pickFiles(options);
      if (files.length > 0) askToNotify();
      return files;
    },
    isHeld: (batch) => incoming.holds(batch),
    onSettled: notifyUploadsEnded,
  });

  const incoming = createIncoming({ uploads });

  /** Another tab signed in or forgot this browser. What this one shows belongs to who was there before. */
  function followOtherTab({ key }) {
    if (key !== TOKEN_KEY && key !== null) return;
    const previous = token;
    token = readToken();
    if (!previous || token === previous) return;
    signIns += 1;
    dropWork();
    if (!token) writeLastNode(null);
    window.location.reload();
  }

  /** Ties the link to the page that shows it. */
  function attachToPage() {
    guardUnload(uploads);
    watchFiles(incoming.expect);
    window.addEventListener('online', uploads.retryNow);
    window.addEventListener('storage', followOtherTab);
  }

  return {
    kind: 'http',
    attachToPage,
    get supportsContent() {
      return doorSupportsContent;
    },
    supportsContentFor,
    onContentSupportChange,
    state,
    tools,
    call,
    setToken,
    forget,
    contentUrl,
    download,
    upload: uploads.upload,
    transfers: uploads.transfers,
    transferControl: uploads.transferControl,
    onTransferEvent: uploads.onTransferEvent,
    share: incoming.share,
    immersive: browserImmersive.immersive,
    canImmersive: browserImmersive.canImmersive,
    onImmersiveChange: browserImmersive.onImmersiveChange,
    keepScreenOn: browserImmersive.keepScreenOn,
  };
}
