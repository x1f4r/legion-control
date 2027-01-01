// Uploads from a browser. The page has no file pipe of its own, so a file goes to the machine in
// pieces through the same tools everything else uses: fs.write, fs.move and, when something went
// wrong on the way, fs.stat. Each piece is authorised and recorded like any other call.
//
// A small file is created under its own name in one call. A larger one grows in a hidden partial
// file beside its destination and takes its name only when every byte has arrived. Nothing is ever
// overwritten: a name that is taken becomes "name (2).ext".

import { joinFilePath } from '../lib/files.js';

// The door takes 4 MiB a request, and base64 adds a third.
export const MAX_CHUNK_BYTES = 2_816 * 1024;
export const SMALL_FILE_BYTES = 1024 * 1024;
const FIRST_CHUNK_BYTES = 1024 * 1024;
const MIN_CHUNK_BYTES = 64 * 1024;
// A piece should take about this long: progress moves, a pause answers soon, and a slow connection
// stays well inside the 30 seconds the door waits for a request.
const CHUNK_TARGET_MS = 1_500;
const CALL_TIMEOUT_MS = 90_000;
const PARALLEL = 3;
const RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
const KEEP_FINISHED = 50;
const NAME_TRIES = 200;
const PROGRESS_INTERVAL_MS = 150;

const TERMINAL = new Set(['done', 'failed', 'cancelled']);

/** "photo.jpg" → "photo (2).jpg"; a folder, or a name that only has a leading dot, gets it at the end. */
export function numberedName(name, number, { folder = false } = {}) {
  if (number <= 1) return name;
  const dot = folder ? -1 : name.lastIndexOf('.');
  return dot > 0 ? `${name.slice(0, dot)} (${number})${name.slice(dot)}` : `${name} (${number})`;
}

async function toBase64(blob) {
  if (typeof FileReader === 'function') {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result).slice(String(reader.result).indexOf(',') + 1));
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(blob);
    });
  }
  const bytes = new Uint8Array(await blob.arrayBuffer());
  let text = '';
  for (let i = 0; i < bytes.length; i += 0x8000) text += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(text);
}

/**
 * One file on its way. `part` is its partial file, `unsure` whether a piece may still be on its way
 * to that, `maybe` the name it may have taken when the answer to that was lost, and `name` the one
 * it has.
 */
const entryOf = (file, parts) => ({
  file,
  parts,
  sent: 0,
  done: false,
  part: null,
  unsure: false,
  maybe: null,
  name: null,
});

/**
 * Sorts what a person chose into what becomes one row each: a loose file, or a whole folder.
 * Takes `File`s, `{ file, path }` with a path relative to the folder dropped, and `{ path }` alone
 * for an empty folder.
 */
export function groupUploads(files) {
  const groups = [];
  const folders = new Map();
  for (const item of files || []) {
    const file = item?.file || (typeof item?.slice === 'function' ? item : null);
    const relative = item?.path || file?.webkitRelativePath || file?.name || '';
    const parts = String(relative).split('/').filter((part) => part && part !== '.');
    if (parts.length === 0 || parts.includes('..')) continue;
    if (file && parts.length === 1) {
      groups.push({ name: parts[0], folder: false, files: [entryOf(file, [])] });
      continue;
    }
    let group = folders.get(parts[0]);
    if (!group) {
      group = { name: parts[0], folder: true, files: [], dirs: [] };
      folders.set(parts[0], group);
      groups.push(group);
    }
    if (file) group.files.push(entryOf(file, parts.slice(1)));
    else if (parts.length > 1) group.dirs.push(parts.slice(1));
  }
  return groups;
}

/** Opens the browser's file (or folder) picker. Resolves with no files when the person cancels. */
export function pickFiles({ folder = false, doc = document } = {}) {
  return new Promise((resolve) => {
    const input = doc.createElement('input');
    input.type = 'file';
    input.multiple = true;
    input.hidden = true;
    if (folder) input.webkitdirectory = true;
    const settle = () => {
      input.remove();
      resolve(Array.from(input.files || []));
    };
    input.addEventListener('change', settle, { once: true });
    input.addEventListener('cancel', settle, { once: true });
    // Safari only opens the picker of an input that is in the page.
    doc.body.appendChild(input);
    input.click();
  });
}

function randomId() {
  return Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, '0')).join('');
}

/** A hidden name in `dir` that nothing else has or will have. */
const partIn = (dir) => joinFilePath(dir, `.legion-put-${randomId()}.legion-part`);

/** A call that may or may not have happened: the answer never came. */
function isLost(err) {
  return err?.code === 'unreachable' || err?.code === 'timeout' || err?.code === 'busy';
}

const CANCELLED = Symbol('cancelled');
const PAUSED = Symbol('paused');

const notWhole = () => ({ code: 'conflict', message: 'The file did not arrive whole.', hint: 'Try again.' });

/**
 * @param {{ call?: Function, connection?: () => Function, pick?: typeof pickFiles, now?: () => number, wait?: (ms: number) => Promise<void>, isHeld?: (batch: string) => boolean, onSettled?: (items: object[]) => void }} options
 *   `connection` gives the `call` of whoever is signed in now, which an upload keeps to its end.
 *   `isHeld` names batches that stay listed however old they are, as someone may still retry them.
 *   `onSettled` hears about a batch once nothing of it is left to do.
 */
export function createUploads({
  call,
  connection = () => call,
  pick = pickFiles,
  now = () => Date.now(),
  wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  isHeld = () => false,
  onSettled = null,
}) {
  let jobs = [];
  const listeners = new Set();
  let sequence = 0;
  let clears = 0;
  let sending = 0;
  const places = [];
  let chunkBytes = FIRST_CHUNK_BYTES;
  let notifyTimer = null;

  const snapshot = () => jobs.map((job) => ({ ...job.item }));

  function notify({ soon = false } = {}) {
    if (soon) {
      notifyTimer ??= setTimeout(() => notify(), PROGRESS_INTERVAL_MS);
      return;
    }
    clearTimeout(notifyTimer);
    notifyTimer = null;
    const list = snapshot();
    for (const listener of listeners) {
      try {
        listener(list);
      } catch {
        // One broken listener must not stop an upload.
      }
    }
  }

  function setState(job, state, extra = {}) {
    Object.assign(job.item, { state, error: null, rate: null }, extra);
    if (!jobs.includes(job)) return;
    if (TERMINAL.has(state)) job.item.finished = new Date(now()).toISOString();
    notify();
    if (!TERMINAL.has(state)) return;
    const batch = jobs.filter((other) => other.item.batch === job.item.batch);
    if (state !== 'cancelled' && batch.every((other) => TERMINAL.has(other.item.state))) {
      onSettled?.(batch.map((other) => ({ ...other.item })));
    }
    trimHistory(job.item.batch);
  }

  /** Drops what ended longest ago, a whole batch at a time: how one went is told from all of it. */
  function trimHistory(latest) {
    const kept = new Set([latest]);
    for (const { item } of jobs) if (!TERMINAL.has(item.state) || isHeld(item.batch)) kept.add(item.batch);
    const ended = jobs.filter(({ item }) => !kept.has(item.batch));
    for (const { item } of ended.slice(-KEEP_FINISHED)) kept.add(item.batch);
    jobs = jobs.filter(({ item }) => kept.has(item.batch));
  }

  function wakeUp(job) {
    for (const resume of job.waiting.splice(0)) resume();
  }

  const woken = (job) => new Promise((resolve) => job.waiting.push(resolve));

  /** Leaves the work here when the person paused or cancelled it. */
  function checkpoint(job) {
    if (job.cancelled) throw CANCELLED;
    if (job.paused) throw PAUSED;
  }

  /** Waits before asking a machine again that did not answer, or gives up with its error. */
  async function backOff(job, attempt, err) {
    if (attempt >= RETRY_DELAYS_MS.length) throw err;
    await Promise.race([wait(RETRY_DELAYS_MS[attempt]), woken(job)]);
    checkpoint(job);
  }

  const tool = (job, name, args) =>
    job.call(name, args, { on: job.item.machine, signal: AbortSignal.timeout(CALL_TIMEOUT_MS) });

  /** Calls a tool whose repetition does no harm until it answers. */
  async function ask(job, name, args) {
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await tool(job, name, args);
      } catch (err) {
        if (!isLost(err)) throw err;
        await backOff(job, attempt, err);
      }
    }
  }

  async function sizeOnDisk(job, path) {
    try {
      return Number((await ask(job, 'fs.stat', { path }))?.size ?? 0);
    } catch (err) {
      if (err?.code === 'not_found') return null;
      throw err;
    }
  }

  /** Whether the file at `path` is the one in `content`. A machine answers with less than asked. */
  async function holds(job, path, content, size) {
    if ((await sizeOnDisk(job, path)) !== size) return false;
    for (let at = 0; at < content.length; ) {
      const there = await ask(job, 'fs.read', { path, offset: (at / 4) * 3, length: size, encoding: 'base64' });
      if (!there?.content || !content.startsWith(there.content, at)) return false;
      at += there.content.length;
    }
    return true;
  }

  /** `file` is the whole of `blob`. In a folder of many, its name says which one to look at. */
  async function read(file, blob = file) {
    try {
      return await toBase64(blob);
    } catch {
      throw {
        code: 'failed',
        message: `${file.name || 'This file'} can no longer be read. It was moved, changed or removed.`,
        hint: 'Choose it again.',
      };
    }
  }

  const bytesSent = (job) => job.group.files.reduce((sum, file) => sum + file.sent, 0);

  function progress(job, entry, sent) {
    entry.sent = sent;
    job.item.bytes_done = bytesSent(job);
    const seconds = (now() - job.rateFrom.at) / 1000;
    if (seconds >= 1) {
      const rate = Math.max(0, job.item.bytes_done - job.rateFrom.bytes) / seconds;
      job.item.rate = job.item.rate ? job.item.rate * 0.5 + rate * 0.5 : rate;
      job.rateFrom = { at: now(), bytes: job.item.bytes_done };
    }
    notify({ soon: true });
  }

  /** Tries `act` with "name", "name (2)", and so on until one is free. */
  async function withFreeName(name, options, act) {
    for (let number = 1; ; number += 1) {
      const candidate = numberedName(name, number, options);
      try {
        await act(candidate);
        return candidate;
      } catch (err) {
        if (err?.code !== 'exists' || number >= NAME_TRIES) throw err;
      }
    }
  }

  async function sendSmall(job, entry, dir, name) {
    const { file } = entry;
    const content = await read(file);
    return withFreeName(name, {}, async (candidate) => {
      const path = joinFilePath(dir, candidate);
      for (let attempt = 0; ; attempt += 1) {
        checkpoint(job);
        try {
          const written = await tool(job, 'fs.write', { path, content, encoding: 'base64', mode: 'create' });
          if (written?.size !== file.size) throw notWhole();
          return;
        } catch (err) {
          if (err?.code === 'exists' && entry.maybe === candidate) {
            // The answer to an earlier try was lost. If that try worked, the file is already there.
            if (await holds(job, path, content, file.size)) return;
          }
          // An older Legion says of a folder with this name only that it is not a file.
          if (err?.code === 'invalid_args' && (await sizeOnDisk(job, path)) !== null) throw { ...err, code: 'exists' };
          if (!isLost(err)) throw err;
          entry.maybe = candidate;
          await backOff(job, attempt, err);
        }
      }
    });
  }

  /** Gives what lies at `held.part` the name `name`, or the next free one, which this returns. */
  const takeName = (job, held, dir, name, options) =>
    withFreeName(name, options, async (candidate) => {
      for (let attempt = 0; ; attempt += 1) {
        checkpoint(job);
        try {
          await tool(job, 'fs.move', { from: held.part, to: joinFilePath(dir, candidate), overwrite: false });
          return;
        } catch (err) {
          if (attempt > 0 && (await sizeOnDisk(job, held.part)) === null) return;
          if (!isLost(err)) throw err;
          held.maybe = candidate;
          await backOff(job, attempt, err);
        }
      }
    });

  /** Adds a piece to the partial file, which has `offset` bytes, and returns how many it has then. */
  async function append(job, entry, offset, content) {
    const args = { path: entry.part, content, encoding: 'base64', mode: 'append' };
    if (!job.oldNode) {
      try {
        return (await tool(job, 'fs.write', { ...args, expect_size: offset }))?.size;
      } catch (err) {
        // A machine from before `expect_size` refuses what it does not know, and writes nothing.
        if (err?.code !== 'invalid_args') throw err;
        job.oldNode = true;
      }
    }
    return (await tool(job, 'fs.write', args))?.size;
  }

  /**
   * Where the partial file goes on. All, part or nothing of the last piece may have arrived. One
   * that is still on its way is refused when it comes, as the file has another size by then. An
   * older machine would add it, so there the file starts again under another name.
   */
  async function resumeAt(job, entry, dir) {
    if (job.oldNode && entry.unsure) {
      const { part } = entry;
      Object.assign(entry, { part: partIn(dir), unsure: false, sent: 0 });
      await tool(job, 'fs.remove', { path: part }).catch(() => {});
      return 0;
    }
    const size = (await sizeOnDisk(job, entry.part)) ?? 0;
    if (size > entry.file.size) throw notWhole();
    return size;
  }

  /** Sends a large file to its partial file and gives it its name, which this returns. */
  async function place(job, entry, dir, name) {
    const { file } = entry;
    let offset = 0;
    if (entry.part) {
      // Nothing else uses the partial file's name, so once it is gone the move happened.
      if (entry.maybe && (await sizeOnDisk(job, entry.part)) === null) return entry.maybe;
      offset = await resumeAt(job, entry, dir);
      progress(job, entry, offset);
    } else {
      Object.assign(entry, { part: partIn(dir), unsure: false, maybe: null });
    }
    for (let attempt = 0; offset < file.size; ) {
      checkpoint(job);
      const length = Math.min(chunkBytes, file.size - offset);
      const content = await read(file, file.slice(offset, offset + length));
      const startedAt = now();
      try {
        if ((await append(job, entry, offset, content)) !== offset + length) throw notWhole();
        offset += length;
        const wanted = Math.min(length * 2, (length * CHUNK_TARGET_MS) / Math.max(1, now() - startedAt));
        if (length >= chunkBytes) chunkBytes = Math.round(Math.max(MIN_CHUNK_BYTES, Math.min(MAX_CHUNK_BYTES, wanted)));
        // A file that starts again has only so many tries, however far each of them comes.
        if (!job.oldNode) attempt = 0;
      } catch (err) {
        // The machine refused a piece for a file of another size: a late one came in between.
        const late = entry.unsure && !job.oldNode && err?.code === 'conflict';
        if (!isLost(err) && !late) throw err;
        entry.unsure = true;
        if (!late) chunkBytes = Math.max(MIN_CHUNK_BYTES, Math.round(chunkBytes / 2));
        await backOff(job, attempt, err);
        attempt += 1;
        offset = await resumeAt(job, entry, dir);
      }
      progress(job, entry, offset);
    }
    return takeName(job, entry, dir, name);
  }

  async function sendLarge(job, entry, dir, name) {
    // Kept until it is checked: a file that has its name must not be sent again.
    entry.name ??= await place(job, entry, dir, name);
    entry.part = null;
    const finalName = entry.name;
    const size = await sizeOnDisk(job, joinFilePath(dir, finalName));
    if (size !== entry.file.size) {
      entry.name = null;
      throw notWhole();
    }
    return finalName;
  }

  /** Sends one file, when one of the few places for it is free. */
  async function send(job, entry, dir, name) {
    while (sending >= PARALLEL) await new Promise((resolve) => places.push(resolve));
    sending += 1;
    try {
      checkpoint(job);
      const sent = entry.file.size <= SMALL_FILE_BYTES ? sendSmall : sendLarge;
      entry.name = await sent(job, entry, dir, name);
      entry.done = true;
      progress(job, entry, entry.file.size);
      return entry.name;
    } finally {
      sending -= 1;
      places.shift()?.();
    }
  }

  /**
   * Windows reads a backslash in a name as a separator, so `..\` would lead out of the chosen
   * folder. To other systems it is a character like any other, and there it stays. `a\b` and `a_b`
   * in one folder stay two, as two folders of one name would become one.
   */
  async function makeNamesSafe(job) {
    const { group } = job;
    const paths = [...group.files.map((entry) => entry.parts), ...(group.dirs || [])];
    if (![[group.name], ...paths].some((parts) => parts.some((part) => part.includes('\\')))) return;
    try {
      const { os } = await ask(job, 'meta.version', {});
      if (os && os !== 'windows') return;
    } catch (err) {
      // A role may hide which system it is. Then the names have to be safe on any.
      if (err?.code !== 'denied') throw err;
    }
    checkpoint(job);
    group.name = group.name.replaceAll('\\', '_');
    const pathTo = (parts, i, name = parts[i]) => [...parts.slice(0, i), name].join('/');
    const taken = new Set(paths.flatMap((parts) => parts.map((_, i) => pathTo(parts, i))));
    const names = new Map();
    for (const parts of paths) {
      const source = [...parts];
      source.forEach((part, i) => {
        if (!part.includes('\\')) return;
        const from = pathTo(source, i);
        for (let number = 1; !names.has(from); number += 1) {
          const name = numberedName(part.replaceAll('\\', '_'), number, { folder: i < source.length - 1 });
          if (taken.has(pathTo(source, i, name))) continue;
          taken.add(pathTo(source, i, name));
          names.set(from, name);
        }
        parts[i] = names.get(from);
      });
    }
  }

  /**
   * Makes the folder under a name nobody else has before it takes its own. Whether a folder that is
   * already there is the one a lost answer was about could not be told otherwise.
   */
  async function makeRoot(job) {
    const { root, group } = job;
    if (root.part && root.maybe && (await sizeOnDisk(job, root.part)) === null) return root.maybe;
    if (!root.part) Object.assign(root, { part: partIn(job.dir), maybe: null });
    await ask(job, 'fs.mkdir', { path: root.part, parents: false }).catch((err) => {
      if (err?.code !== 'exists') throw err;
    });
    return takeName(job, root, job.dir, group.name, { folder: true });
  }

  /** Takes back that `entry` was sent, so that it is sent from its start. */
  function sendAgain(job, entry) {
    Object.assign(entry, entryOf(entry.file, entry.parts));
    progress(job, entry, 0);
  }

  async function sendFolder(job) {
    const { root } = job;
    if (root.path && (await sizeOnDisk(job, root.path)) === null) {
      // Someone removed the folder since. What was sent went with it.
      root.path = null;
      for (const entry of job.group.files) sendAgain(job, entry);
    }
    if (!root.path) {
      const name = await makeRoot(job);
      Object.assign(root, { path: joinFilePath(job.dir, name), part: null });
      Object.assign(job.item, { name, path: root.path });
    }
    const made = new Map();
    const folderFor = (parts) => {
      checkpoint(job);
      const path = parts.reduce(joinFilePath, root.path);
      if (parts.length > 0 && !made.has(path)) made.set(path, ask(job, 'fs.mkdir', { path, parents: true }));
      return Promise.resolve(made.get(path)).then(() => path);
    };
    for (const parts of job.group.dirs) await folderFor(parts);
    const left = [...job.group.files];
    let failure = null;
    const worker = async () => {
      while (!failure && left.length > 0) {
        const entry = left.shift();
        try {
          const dir = await folderFor(entry.parts.slice(0, -1));
          if (entry.done) {
            // Sent before a pause or a failure, and it may be gone since.
            if ((await sizeOnDisk(job, joinFilePath(dir, entry.name))) === entry.file.size) continue;
            sendAgain(job, entry);
          }
          await send(job, entry, dir, entry.parts.at(-1));
        } catch (err) {
          failure ??= err;
        }
      }
    };
    await Promise.all(Array.from({ length: PARALLEL }, worker));
    if (failure) throw failure;
  }

  /** Best effort: a role that may write but not remove leaves the hidden partial file behind. */
  async function removeParts(job) {
    for (const entry of [job.root, ...job.group.files]) {
      const { part } = entry;
      entry.part = null;
      if (!entry.done) entry.sent = 0;
      if (part) await tool(job, 'fs.remove', { path: part }).catch(() => {});
    }
    job.item.bytes_done = bytesSent(job);
  }

  async function run(job) {
    try {
      job.rateFrom = { at: now(), bytes: job.item.bytes_done };
      setState(job, 'running');
      await makeNamesSafe(job);
      if (job.group.folder) {
        await sendFolder(job);
      } else {
        const name = await send(job, job.group.files[0], job.dir, job.group.name);
        Object.assign(job.item, { name, path: joinFilePath(job.dir, name) });
      }
      // Also when it was cancelled during the last call: everything is there.
      job.started = false;
      setState(job, 'done', { bytes_done: job.item.bytes_total });
    } catch (err) {
      // After a pause or a lost connection the partial file stays, so that Resume goes on from there.
      if (err !== PAUSED && !isLost(err)) await removeParts(job);
      // Before anyone hears of it: whoever does may ask to resume.
      job.started = false;
      if (err === CANCELLED || job.cancelled) setState(job, 'cancelled');
      else if (err === PAUSED) setState(job, job.paused ? 'paused' : 'queued');
      else setState(job, 'failed', { error: err });
    }
  }

  function pump() {
    const active = jobs.filter((job) => job.started).length;
    for (const job of jobs.filter((each) => each.item.state === 'queued' && !each.started).slice(0, PARALLEL - active)) {
      job.started = true;
      run(job).then(pump);
    }
  }

  /**
   * Queues files for `machine:dir` and returns at once. Without `files` the browser's picker opens,
   * which needs the click that led here; `folder` makes it pick a folder.
   */
  async function upload({ machine, dir, files = null, folder = false } = {}) {
    const before = clears;
    const groups = groupUploads(files || (await pick({ folder })));
    // Whoever opened the picker may have signed out before choosing.
    if (groups.length === 0 || before !== clears) return null;
    const mine = connection();
    const batch = `browser-batch-${(sequence += 1)}`;
    const ids = groups.map((group) => {
      const id = `browser-up-${(sequence += 1)}`;
      const loose = group.folder ? null : group.files[0].file;
      jobs.push({
        call: mine,
        group,
        dir: dir || '~',
        root: { path: null, part: null, maybe: null },
        oldNode: false,
        paused: false,
        cancelled: false,
        started: false,
        waiting: [],
        rateFrom: null,
        item: {
          id,
          batch,
          direction: 'upload',
          machine,
          path: joinFilePath(dir || '~', group.name),
          name: group.name,
          localPath: null,
          mime: loose?.type || null,
          state: 'queued',
          bytes_done: 0,
          bytes_total: group.files.reduce((sum, { file }) => sum + file.size, 0),
          rate: null,
          error: null,
          created: new Date(now()).toISOString(),
          finished: null,
        },
      });
      return id;
    });
    notify();
    pump();
    return { id: ids[0], ids, batch, count: ids.length };
  }

  async function transferControl(id, action) {
    const job = jobs.find((candidate) => candidate.item.id === id);
    if (!job) throw { code: 'not_found', message: 'This upload is no longer listed.', hint: null };
    const { state } = job.item;
    if (action === 'pause' && (state === 'running' || state === 'queued')) {
      job.paused = true;
      setState(job, 'paused', { pausedReason: 'user' });
    } else if (action === 'resume' && (state === 'paused' || state === 'failed')) {
      job.paused = false;
      setState(job, job.started ? 'running' : 'queued', { pausedReason: undefined, finished: null });
      wakeUp(job);
      pump();
    } else if (action === 'cancel' && (!TERMINAL.has(state) || state === 'failed')) {
      job.cancelled = true;
      setState(job, 'cancelling');
      wakeUp(job);
      if (!job.started) {
        await removeParts(job);
        setState(job, 'cancelled');
      }
    }
    return { ...job.item };
  }

  return {
    upload,
    transferControl,
    transfers: async () => snapshot(),
    onTransferEvent(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    /** Stops every upload and forgets it, when whoever started them is no longer signed in. */
    clear() {
      const stopped = jobs;
      jobs = [];
      clears += 1;
      for (const job of stopped) {
        job.cancelled = true;
        wakeUp(job);
        if (!job.started) removeParts(job);
      }
      notify();
    },
    /** Asks again at once wherever an upload waits for a lost connection. */
    retryNow: () => jobs.forEach(wakeUp),
    /** Whether closing the page now would lose something. */
    isBusy: () => jobs.some((job) => !TERMINAL.has(job.item.state)),
  };
}
