// Mock of the Android share target for `?mock=...,share` previews and the share browser tests.
// It holds one share like the app does and keeps its own upload queue beside the mock's transfers.
//
// Flags:
//   share        three pictures (14.2 MB) waiting when the page opens
//   share1       one picture
//   sharetext    a shared text; sharelink a shared link (both show "Nothing to send" until PR 2)
//   shareempty   nothing readable
//   sharemany    over the limit (first 500 kept, the rest refused)
//   shareviewonly  this device may only look at pi
//   sharequiet   notifications are off on this device
//
// Tests drive it through `window.__LEGION_MOCK_SHARE__` (see `controls` below). Without `manual`,
// a send runs by itself: preparing, sending, then done.

const MB = 1_000_000;

function pictures(count, firstSize = 4_800_000) {
  const sizes = [firstSize, 5_100_000, 4_300_000];
  return Array.from({ length: count }, (_, n) => ({
    name: `IMG_${2041 + n}.jpg`,
    size: sizes[n % sizes.length],
    mime: 'image/jpeg',
  }));
}

function summaryFor(spec, id) {
  const kind = spec.kind || 'files';
  const items = kind === 'files' ? spec.items || [] : [];
  const sizeKnown = items.every((it) => Number.isFinite(it.size));
  return {
    id,
    kind,
    count: items.length,
    totalBytes: items.reduce((sum, it) => sum + (Number(it.size) || 0), 0),
    sizeKnown,
    items: items.map((it) => ({ name: it.name, size: Number.isFinite(it.size) ? it.size : null, mime: it.mime || null, ...(it.folder && { folder: true }) })),
    textPreview: spec.text || null,
    saveName: null,
    skipped: spec.skipped || 0,
    folders: spec.folders || 0,
    truncated: Boolean(spec.truncated),
    shortcutMachine: spec.shortcutMachine || null,
    sent: null,
  };
}

function initialSpec(flags) {
  if (flags.has('sharetext')) return { kind: 'text', text: 'Pick up milk and the parcel from the post office on the way home.' };
  if (flags.has('sharelink')) return { kind: 'link', text: 'https://docs.example/guide/getting-started' };
  if (flags.has('shareempty')) return { kind: 'files', items: [], skipped: 2 };
  if (flags.has('sharemany')) return { kind: 'files', items: pictures(500, 1_200_000), skipped: 1, truncated: true };
  if (flags.has('share1')) return { kind: 'files', items: pictures(1) };
  if (flags.has('share')) return { kind: 'files', items: pictures(3) };
  return null;
}

/**
 * Returns link methods to spread over the mock link when a share flag is set: `share`, plus
 * `transfers`, `transferControl`, `onTransferEvent` that add the share's uploads to the mock's
 * own queue, and `call` that grants fs.write where the mock role may write.
 */
export function mountMockShare(flags, base = {}) {
  const enabled = [...flags].some((f) => f.startsWith('share'));
  if (!enabled) return {};

  let seq = 0;
  let batchSeq = 0;
  let held = null;
  const queue = [];
  const watchers = new Set();
  const listeners = new Set();
  const outcomes = {};
  const existing = new Set();
  let manual = false;
  let pump = null;

  const controls = {
    leaveCalls: [],
    discards: [],
    sends: [],
    /** Holds a new share and tells the screen, as Android's share intent does. */
    deliver(spec = { kind: 'files', items: pictures(3) }) {
      seq += 1;
      held = { summary: summaryFor(spec, `s${String(seq).padStart(16, '0')}`), sent: null };
      for (const fn of watchers) fn();
      return held.summary.id;
    },
    /** Stops the automatic run so a test sets every state itself. */
    manual(on = true) {
      manual = Boolean(on);
    },
    /** What a send to `machine` ends in: done, unreachable, denied, gone, no_space, partial, or failed. */
    outcome(machine, kind) {
      outcomes[machine] = kind;
    },
    /**
     * Changes what is sent as item `index`. `missing` is what a cancel leaves unsent of a folder:
     * `{ names, count, total }`.
     */
    patch(index, patch) {
      const id = held?.sent?.ids?.[index];
      const t = queue.find((q) => q.id === id);
      if (t) Object.assign(t, patch);
      emit();
    },
    /** Names already on the machine, so a send saves them as "name (2).ext". */
    exists(...names) {
      for (const n of names) existing.add(n);
    },
    ids: () => (held?.sent ? [...held.sent.ids] : []),
    items: () => queue.map((t) => ({ ...t })),
    patchAll(patch) {
      for (const id of held?.sent?.ids || []) {
        const t = queue.find((q) => q.id === id);
        if (t) Object.assign(t, typeof patch === 'function' ? patch(t) : patch);
      }
      emit();
    },
    held: () => (held ? { ...held.summary, sent: held.sent } : null),
  };

  function snapshot() {
    return queue.map((t) => ({ ...t }));
  }

  async function baseList() {
    try {
      return typeof base.transfers === 'function' ? (await base.transfers()) || [] : [];
    } catch {
      return [];
    }
  }

  let lastBase = [];
  function emit() {
    const list = [...snapshot(), ...lastBase];
    for (const fn of listeners) {
      try {
        fn(list);
      } catch {
        // Keep notifying the other screens.
      }
    }
  }

  function finishItem(t, machine) {
    const kind = outcomes[machine] || 'done';
    const now = new Date().toISOString();
    t.rate = 0;
    t.phase = undefined;
    t.phase_bytes = undefined;
    if (kind === 'done' || (kind === 'partial' && t.index === 0)) {
      t.state = 'done';
      t.bytes_done = t.bytes_total;
      t.finished = now;
      if (existing.has(t.name)) {
        const dot = t.name.lastIndexOf('.');
        t.name = dot > 0 ? `${t.name.slice(0, dot)} (2)${t.name.slice(dot)}` : `${t.name} (2)`;
        t.path = `${t.path.slice(0, t.path.lastIndexOf('/') + 1)}${t.name}`;
      }
      return;
    }
    t.state = 'failed';
    t.finished = now;
    const errors = {
      unreachable: { code: 'unreachable', message: `${machine} did not answer.` },
      partial: { code: 'unreachable', message: `${machine} did not answer.` },
      denied: { code: 'denied', message: `This device may not use fs.write on ${machine}.` },
      gone: { code: 'not_found', message: 'Android withdrew access to this shared file.', reason: 'share_source_gone' },
      no_space: { code: 'failed', message: 'Not enough space.', reason: 'no_space' },
      failed: { code: 'failed', message: 'The disk is full.' },
    };
    t.error = errors[kind] || errors.failed;
  }

  function tick() {
    if (manual) return;
    let changed = false;
    const running = queue.filter((t) => t.state === 'running');
    if (running.length === 0) {
      const next = queue.find((t) => t.state === 'queued');
      if (next) {
        next.state = 'running';
        next.phase = 'preparing';
        next.phase_bytes = 0;
        changed = true;
      }
    }
    for (const t of queue.filter((q) => q.state === 'running')) {
      changed = true;
      if (t.phase === 'preparing') {
        t.phase_bytes = Math.min(t.bytes_total, t.phase_bytes + Math.ceil(t.bytes_total * 0.5));
        if (t.phase_bytes >= t.bytes_total) {
          t.phase = 'sending';
          t.phase_bytes = undefined;
        }
        continue;
      }
      const outcome = outcomes[t.machine];
      if (outcome && outcome !== 'done' && !(outcome === 'partial' && t.index === 0)) {
        finishItem(t, t.machine);
        continue;
      }
      t.bytes_done = Math.min(t.bytes_total, t.bytes_done + Math.ceil(t.bytes_total * 0.34));
      t.rate = 6 * MB;
      if (t.bytes_done >= t.bytes_total) finishItem(t, t.machine);
    }
    if (changed) emit();
    if (!queue.some((t) => t.state === 'queued' || t.state === 'running')) {
      clearInterval(pump);
      pump = null;
    }
  }

  function startPump() {
    if (!pump) pump = setInterval(tick, 300);
  }

  function err(code, message) {
    return { code, message, hint: null, machine: null };
  }

  const share = {
    async pending() {
      return held ? { ...held.summary, sent: held.sent ? { ...held.sent } : null } : null;
    },
    async send({ id, machine, dir } = {}) {
      if (!held || held.summary.id !== id) throw err('not_found', 'This share is no longer held.');
      if (held.summary.kind !== 'files') throw err('unsupported', 'Text and links come later.');
      const members = (held.sent?.ids || []).map((mid) => queue.find((t) => t.id === mid));
      if (members.some((t) => t && ['queued', 'running', 'paused', 'cancelling'].includes(t.state))) {
        throw err('conflict', 'This share is still being sent.');
      }
      controls.sends.push({ id, machine, dir });
      const sameTarget = held.sent && held.sent.machine === machine && held.sent.dir === dir;
      batchSeq += 1;
      const batch = sameTarget ? held.sent.batch : `b-mock-${batchSeq}`;
      const created = new Date().toISOString();
      const ids = held.summary.items.map((it, index) => {
        const prev = sameTarget ? members[index] : null;
        if (prev && prev.state === 'done') return prev.id;
        if (prev && prev.state === 'failed') {
          Object.assign(prev, { state: 'queued', error: null, finished: null, bytes_done: 0 });
          return prev.id;
        }
        const t = {
          id: `st-${batchSeq}-${index}`,
          index,
          direction: 'upload',
          machine,
          path: `${dir.replace(/\/+$/, '')}/${it.name}`,
          name: it.name,
          localPath: `share://${id}/${index}`,
          mime: it.mime || 'application/octet-stream',
          state: 'queued',
          bytes_done: 0,
          bytes_total: it.size || 0,
          rate: 0,
          error: null,
          created,
          finished: null,
          hash: null,
          canOpen: false,
          batch,
        };
        queue.unshift(t);
        return t.id;
      });
      held.sent = { batch, machine, dir, ids };
      emit();
      startPump();
      return { batch, ids, count: ids.length, notifications: !flags.has('sharequiet') };
    },
    async discard(id) {
      controls.discards.push(id);
      if (!held || held.summary.id !== id) return;
      for (const mid of held.sent?.ids || []) {
        const t = queue.find((q) => q.id === mid);
        if (t && ['queued', 'running', 'paused'].includes(t.state)) {
          t.state = 'cancelled';
          t.unsent = t.missing;
          t.rate = 0;
          t.finished = new Date().toISOString();
        }
      }
      held = null;
      emit();
    },
    watch(listener) {
      if (typeof listener !== 'function') return () => {};
      watchers.add(listener);
      return () => watchers.delete(listener);
    },
    leave() {
      controls.leaveCalls.push(Date.now());
    },
  };

  const spec = initialSpec(flags);
  if (spec) controls.deliver(spec);
  if (typeof window !== 'undefined') window.__LEGION_MOCK_SHARE__ = controls;

  return {
    share,
    async call(tool, args, options) {
      const res = await base.call(tool, args, options);
      if (tool !== 'meta.whoami' || !res || !Array.isArray(res.tools)) return res;
      const machine = options?.on || res.node;
      const viewOnly = flags.has('shareviewonly') && machine === 'pi';
      const mayWrite = res.tools.includes('fs.mkdir') && !viewOnly;
      const tools = viewOnly ? res.tools.filter((t) => t !== 'fs.mkdir' && t !== 'fs.write') : res.tools;
      return { ...res, role: viewOnly ? 'observer' : res.role, tools: mayWrite && !tools.includes('fs.write') ? [...tools, 'fs.write'] : tools };
    },
    async transfers() {
      lastBase = await baseList();
      return [...snapshot(), ...lastBase];
    },
    async transferControl(id, action) {
      const t = queue.find((q) => q.id === id);
      if (!t) return base.transferControl(id, action);
      if (action === 'resume' && (t.state === 'paused' || t.state === 'failed')) {
        Object.assign(t, { state: 'running', error: null, pausedReason: undefined });
        startPump();
      } else if (action === 'pause' && t.state === 'running') {
        Object.assign(t, { state: 'paused', pausedReason: 'user' });
      } else if (action === 'cancel') {
        Object.assign(t, { state: 'cancelled', finished: new Date().toISOString() });
      }
      emit();
      return { ...t };
    },
    onTransferEvent(listener) {
      if (typeof listener !== 'function') return () => {};
      listeners.add(listener);
      const off =
        typeof base.onTransferEvent === 'function'
          ? base.onTransferEvent((list) => {
              lastBase = Array.isArray(list) ? list : [];
              listener([...snapshot(), ...lastBase]);
            })
          : () => {};
      return () => {
        listeners.delete(listener);
        off();
      };
    },
  };
}
