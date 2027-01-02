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
// How long the look at what came of a lost answer may take once an upload goes no further, as in the
// apps. After Cancel, a small file on its way has some of that to arrive.
const LOOK_TIMEOUT_MS = 5_000;
const ARRIVE_TIMEOUT_MS = 2_500;
const PARALLEL = 3;
const RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
const KEEP_FINISHED = 50;
const NAME_TRIES = 200;
const PROGRESS_INTERVAL_MS = 150;
// How often a silent machine is asked to remove what it still has of an upload that is over: half an hour.
const MAX_REMOVE_TRIES = 60;
// Linux takes no more in a name, and a machine needs some of it for its own while it writes a file.
const MAX_NAME_BYTES = 255;
const MAX_WRITE_NAME_BYTES = 200;
const MAX_EXTENSION_LENGTH = 32;
// Then it is not about the files any more, as with a full disk.
const MAX_REFUSALS_IN_A_ROW = 10;

const TERMINAL = new Set(['done', 'failed', 'cancelled']);

const bytesIn = (text) => new TextEncoder().encode(text).length;

/**
 * "photo.jpg" → "photo (2).jpg"; a folder, or a name that only has a leading dot, gets it at the end.
 * A name too long for a machine loses the end of its stem, also as number 1.
 */
export function numberedName(name, number, { folder = false } = {}) {
  const dot = folder ? -1 : name.lastIndexOf('.');
  const at = dot > 0 && name.length - dot <= MAX_EXTENSION_LENGTH ? dot : name.length;
  const tail = `${number > 1 ? ` (${number})` : ''}${name.slice(at)}`;
  const room = MAX_NAME_BYTES - bytesIn(tail);
  const stem = name.slice(0, at);
  if (bytesIn(stem) <= room) return stem + tail;
  let cut = '';
  let used = 0;
  for (const char of stem) {
    used += bytesIn(char);
    if (used > room) break;
    cut += char;
  }
  return cut.replace(/[. ]+$/, '') + tail;
}

/** The name Windows takes instead of `name`, which is `name` itself unless something in it is forbidden. */
export function windowsName(name) {
  return name
    .replace(/[\\:*?"<>|\u0000-\u001f]/g, '_')
    .replace(/[. ]$/, '_')
    .replace(/^(?=(con|prn|aux|nul|conin\$|conout\$|(com|lpt)[1-9¹²³]) *(\.|$))/i, '_');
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
 * How far a file is. `part` is its partial file, `unsure` whether a piece may still be on its way to
 * that, `number` which of its names it tries, `maybe` the one it may have taken when the answer to
 * that was lost, `twice` whether it may also be there under one before that, and `name` the one it has.
 */
const notSent = () => ({ sent: 0, done: false, part: null, unsure: false, number: 1, maybe: null, twice: false, name: null });

/** One file on its way, and where it lay in its folder. */
const entryOf = (file, parts) => ({ file, parts, source: [...parts], ...notSent() });

/**
 * Where a file lies in the folder that was chosen. Chrome turns each backslash of that path into a
 * "/", and only the file's own name still has it.
 */
function pathOf(file) {
  const name = file?.name || '';
  const path = file?.webkitRelativePath || name;
  const last = `/${name.replaceAll('\\', '/')}`;
  return path.endsWith(last) ? path.slice(0, 1 - last.length) + name : path;
}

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
    const relative = item?.path || pathOf(file);
    const parts = String(relative).split('/').filter((part) => part && part !== '.');
    if (parts.length === 0 || parts.includes('..')) continue;
    if (file && parts.length === 1) {
      groups.push({ name: parts[0], folder: false, files: [entryOf(file, [])] });
      continue;
    }
    let group = folders.get(parts[0]);
    if (!group) {
      group = { name: parts[0], source: parts[0], folder: true, files: [], dirs: [] };
      folders.set(parts[0], group);
      groups.push(group);
    }
    if (file) group.files.push(entryOf(file, parts.slice(1)));
    else if (parts.length > 1) group.dirs.push({ parts: parts.slice(1), source: parts.slice(1) });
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

/** A call that may or may not have happened: the answer never came. A machine that stops says `cancelled`. */
export const isLost = (err) => ['unreachable', 'timeout', 'busy', 'cancelled'].includes(err?.code);

/** For a role that may write but not look: `otherwise` stands in for what the machine would not say. */
const unlessDenied = (otherwise) => (err) => {
  if (err?.code !== 'denied') throw err;
  return otherwise;
};

/** What became of the names in a folder: of the folders in it, and then of its files. */
function renamedIn({ files, dirs }) {
  const folders = new Map();
  const note = (parts, source) =>
    parts.forEach((saved, i) => {
      if (saved !== source[i]) folders.set(source.slice(0, i + 1).join('/'), { original: source[i], saved });
    });
  for (const { parts, source } of files) note(parts.slice(0, -1), source);
  for (const { parts, source } of dirs) note(parts, source);
  const changed = files.filter(({ name, source }) => name !== source.at(-1));
  return [...folders.values(), ...changed.map(({ name, source }) => ({ original: source.at(-1), saved: name }))];
}

const CANCELLED = Symbol('cancelled');
const PAUSED = Symbol('paused');

/** The name a disk in a format of Windows takes where another system runs: `CON` is fine there. */
const diskName = (name) => (/[\\:*?"<>|\u0000-\u001f]| $/.test(name) ? windowsName(name) : name);

/** Whether such a disk refuses a name in `path`. */
const isOdd = (path) => path.split('/').some((name) => diskName(name) !== name);

/** Whether `entry` may have arrived although nobody could say so. */
const isUnsure = (entry) => !entry.done && Boolean(entry.maybe || entry.twice || entry.name);

const stopsAll = (err) => err === CANCELLED || err === PAUSED || isLost(err);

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
  /** The files on their way and their uploads, and who waits to be one of them. */
  const places = new Map();
  /** Those of them with bytes on their way right now. */
  const sending = new Set();
  const line = [];
  let chunkBytes = FIRST_CHUNK_BYTES;
  let notifyTimer = null;

  /** Machines that gave no answer and are asked again after a while. */
  const silentMachines = () => new Set(jobs.filter(({ item }) => item.waiting).map(({ item }) => item.machine));

  function snapshot() {
    const silent = silentMachines();
    return jobs.map(({ item }) => ({ ...item, waiting: item.waiting || (item.state === 'queued' && silent.has(item.machine)) }));
  }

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
    Object.assign(job.item, { state, error: null, rate: null, unsent: null, unsure: false, waiting: false }, extra);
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
    moveUp();
  }

  /** Ends the waits and the calls of a `job` that was cancelled, and gives the look at it its time. */
  function stopNow(job) {
    job.look = AbortSignal.timeout(LOOK_TIMEOUT_MS);
    job.stop.abort();
    for (const [call, creates] of job.calls) {
      if (creates) setTimeout(() => call.abort(), ARRIVE_TIMEOUT_MS);
      else call.abort();
    }
    wakeUp(job);
  }

  const moveUp = () => line.splice(0).forEach((look) => look());

  /** Waits until `entry` is one of the few files on their way. One that was before comes first. */
  async function takePlace(job, entry, { again = false } = {}) {
    while (!places.has(entry) && places.size >= PARALLEL) {
      await new Promise((look) => (again ? line.unshift(look) : line.push(look)));
      checkpoint(job);
    }
    places.set(entry, job);
  }

  function leavePlace(entry) {
    if (places.delete(entry)) moveUp();
  }

  const woken = (job) => new Promise((resolve) => job.waiting.push(resolve));

  /** Leaves the work here when the person paused or cancelled it. */
  function checkpoint(job) {
    if (job.cancelled) throw CANCELLED;
    if (job.paused) throw PAUSED;
  }

  /** Waits for a place to send bytes to `path`. Whether a silent machine answers again is asked before that. */
  async function readyToSend(job, entry, path) {
    if (job.item.waiting) {
      await ask(job, 'fs.stat', { path }).catch((err) => {
        if (stopsAll(err)) throw err;
      });
    }
    await takePlace(job, entry, { again: true });
  }

  async function sendBytes(job, entry, args) {
    sending.add(entry);
    try {
      return await tool(job, 'fs.write', { ...args, encoding: 'base64' });
    } finally {
      sending.delete(entry);
    }
  }

  /**
   * Waits before asking a machine again that did not answer, or gives up with its error. What goes
   * to other machines moves up meanwhile.
   */
  async function backOff(job, attempt, err) {
    checkpoint(job);
    if (attempt >= RETRY_DELAYS_MS.length) throw err;
    job.item.waiting = true;
    notify();
    for (const [entry, of] of places) if (of === job && !sending.has(entry)) leavePlace(entry);
    pump();
    await Promise.race([wait(RETRY_DELAYS_MS[attempt]), woken(job)]);
    checkpoint(job);
  }

  async function tool(job, name, args, look) {
    if (job.cancelled && !look) throw CANCELLED;
    const limit = new AbortController();
    const late = setTimeout(() => limit.abort(new DOMException('No answer in time.', 'TimeoutError')), CALL_TIMEOUT_MS);
    if (!look) job.calls.set(limit, args.mode === 'create');
    try {
      const answer = await job.call(name, args, { on: job.item.machine, signal: look || limit.signal });
      answered(job);
      return answer;
    } catch (err) {
      if (!isLost(err)) answered(job);
      throw err;
    } finally {
      clearTimeout(late);
      job.calls.delete(limit);
    }
  }

  function answered(job) {
    if (!job.item.waiting) return;
    job.item.waiting = false;
    notify();
    pump();
  }

  /** Calls a tool whose repetition does no harm until it answers, or once when it is part of a `look`. */
  async function ask(job, name, args, look) {
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await tool(job, name, args, look);
      } catch (err) {
        // Refused after a lost answer, it may have happened all the same.
        if (!isLost(err) || look) throw attempt > 0 ? Object.assign(err, { unsure: true }) : err;
        await backOff(job, attempt, err);
      }
    }
  }

  /** What is at `path`, or null. */
  const stat = (job, path, look) =>
    ask(job, 'fs.stat', { path }, look).catch((err) => {
      if (err?.code === 'not_found') return null;
      throw err;
    });

  const sizeOnDisk = (job, path, look) => stat(job, path, look).then((found) => found && Number(found.size ?? 0));

  /** Undefined for a role that may not look. */
  const isFolder = (job, path) => stat(job, path).then((found) => found?.kind === 'dir', unlessDenied(undefined));

  /**
   * Whether the file at `path` has `size` bytes. A role that may not look may still add nothing to
   * it, which the machine refuses when the file has another size. Undefined when a machine from
   * before `expect_size` cannot say.
   */
  async function hasSize(job, path, size, look) {
    try {
      return (await sizeOnDisk(job, path, look)) === size;
    } catch (denied) {
      unlessDenied()(denied);
      // This would make an empty file that is not there.
      if (look && size === 0) return undefined;
      try {
        await ask(job, 'fs.write', { path, content: '', mode: 'append', expect_size: size }, look);
        return true;
      } catch (err) {
        if (err?.code === 'conflict' || err?.code === 'not_found') return false;
        if (stopsAll(err)) throw err;
        return undefined;
      }
    }
  }

  /**
   * Whether the file at `path` is the one in `content`. A machine answers with less than asked.
   * Undefined when it does not say what is in it: one of the same size may be someone else's.
   */
  async function holds(job, path, content, size, look) {
    const sized = await hasSize(job, path, size, look);
    if (sized === false) return false;
    for (let at = 0; at < content.length; ) {
      const asked = { path, offset: (at / 4) * 3, length: size, encoding: 'base64' };
      const there = await ask(job, 'fs.read', asked, look).catch(unlessDenied(undefined));
      if (there === undefined) return undefined;
      if (!there?.content || (there.size ?? size) !== size || !content.startsWith(there.content, at)) return false;
      at += there.content.length;
    }
    return size > 0 || sized;
  }

  /** `file` is the whole of `blob`. In a folder of many, its name says which one to look at. */
  async function read(job, file, blob = file, signal = job.stop.signal) {
    let stop;
    const stopped = new Promise((_, reject) => (stop = () => reject(CANCELLED)));
    signal.addEventListener('abort', stop);
    if (signal.aborted) stop();
    try {
      return await Promise.race([toBase64(blob), stopped]);
    } catch (err) {
      if (err === CANCELLED) throw err;
      throw {
        code: 'failed',
        message: `${file.name || 'This file'} can no longer be read. It was moved, changed or removed.`,
        hint: 'Choose it again.',
        named: true,
        reason: 'share_source_gone',
      };
    } finally {
      signal.removeEventListener('abort', stop);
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

  /**
   * Tries `act` with "name", "name (2)", and so on until one is free, and returns what `act` does.
   * After a pause or a failure it goes on with the name it was at, which may be taken by then.
   */
  async function withFreeName(entry, name, options, act) {
    for (; ; entry.number += 1) {
      const candidate = numberedName(name, entry.number, options);
      try {
        return await act(candidate);
      } catch (err) {
        if (err?.code !== 'exists' || entry.number >= NAME_TRIES) throw err;
      }
    }
  }

  async function sendSmall(job, entry, dir, name) {
    const { file } = entry;
    const content = await read(job, file);
    return withFreeName(entry, name, {}, async (candidate) => {
      const path = joinFilePath(dir, candidate);
      for (let attempt = 0; ; attempt += 1) {
        await readyToSend(job, entry, path);
        checkpoint(job);
        try {
          const written = await sendBytes(job, entry, { path, content, mode: 'create' });
          if (written?.size !== file.size) throw notWhole();
          return candidate;
        } catch (err) {
          if (err?.code === 'exists' && entry.maybe === candidate) {
            // The answer to an earlier try was lost. If that try worked, the file is already there.
            // Where nobody can tell whose it is, a second copy is better than none.
            const ours = await holds(job, path, content, file.size);
            if (ours) return candidate;
            if (ours === undefined) entry.twice = true;
          }
          // An older Legion says of a folder with this name only that it is not a file.
          if (err?.code === 'invalid_args' && (await sizeOnDisk(job, path).catch(unlessDenied(null))) !== null) throw { ...err, code: 'exists' };
          if (!isLost(err)) throw err;
          entry.maybe = candidate;
          // Cancel did not wait for it, so it may still come after a look finds nothing.
          if (job.cancelled) entry.twice = true;
          await backOff(job, attempt, err);
        }
      }
    });
  }

  /** Gives what lies at `held.part` the name `name`, or the next free one, which this returns. */
  const takeName = (job, held, dir, name, options) =>
    withFreeName(held, name, options, async (candidate) => {
      for (let attempt = 0; ; attempt += 1) {
        checkpoint(job);
        try {
          await tool(job, 'fs.move', { from: held.part, to: joinFilePath(dir, candidate), overwrite: false });
          return candidate;
        } catch (err) {
          // Nothing else uses the name of the part, so once it is gone an earlier try has moved it.
          if (held.maybe && err?.code === 'not_found') return held.maybe;
          if (!isLost(err)) throw err;
          held.maybe = candidate;
          await backOff(job, attempt, err);
        }
      }
    });

  /** Adds a piece to the partial file, which has `offset` bytes, and returns how many it has then. */
  async function append(job, entry, offset, content) {
    const args = { path: entry.part, content, mode: 'append' };
    if (!job.startsOver) {
      try {
        return (await sendBytes(job, entry, { ...args, expect_size: offset }))?.size;
      } catch (err) {
        // A machine from before `expect_size` refuses what it does not know, and writes nothing.
        if (err?.code !== 'invalid_args') throw err;
        job.startsOver = true;
        checkpoint(job);
      }
    }
    return (await sendBytes(job, entry, args))?.size;
  }

  /**
   * Where the partial file goes on. All, part or nothing of the last piece may have arrived. One
   * that is still on its way is refused when it comes, as the file has another size by then. An
   * older machine would add it, and a role that may not look cannot tell, so there the file starts
   * again under another name.
   */
  async function resumeAt(job, entry, dir) {
    const { part, unsure } = entry;
    const size =
      job.startsOver && unsure
        ? undefined
        : await sizeOnDisk(job, part).catch(unlessDenied(unsure ? undefined : entry.sent));
    if (size === undefined) {
      job.startsOver = true;
      Object.assign(entry, { part: partIn(dir), unsure: false, sent: 0 });
      await tool(job, 'fs.remove', { path: part }).catch(() => {});
    }
    if (size > entry.file.size) throw notWhole();
    return size ?? 0;
  }

  /** Sends a large file to its partial file and gives it its name, which this returns. */
  async function place(job, entry, dir, name) {
    const { file } = entry;
    // All of it is there, and only the answer about its name was lost.
    if (entry.part && entry.maybe) return takeName(job, entry, dir, name);
    let offset = 0;
    if (entry.part) {
      offset = await resumeAt(job, entry, dir);
      progress(job, entry, offset);
    } else {
      // An earlier try that failed may have arrived all the same.
      Object.assign(entry, { part: partIn(dir), unsure: false, twice: entry.twice || Boolean(entry.maybe), maybe: null });
    }
    // An empty file still has to be made.
    let begun = file.size > 0;
    for (let attempt = 0; !begun || offset < file.size; ) {
      const length = Math.min(chunkBytes, file.size - offset);
      const content = await read(job, file, file.slice(offset, offset + length));
      await readyToSend(job, entry, entry.part);
      checkpoint(job);
      const startedAt = now();
      try {
        if ((await append(job, entry, offset, content)) !== offset + length) throw notWhole();
        begun = true;
        offset += length;
        const wanted = Math.min(length * 2, (length * CHUNK_TARGET_MS) / Math.max(1, now() - startedAt));
        if (length >= chunkBytes) chunkBytes = Math.round(Math.max(MIN_CHUNK_BYTES, Math.min(MAX_CHUNK_BYTES, wanted)));
        // A file that starts again has only so many tries, however far each of them comes.
        if (!job.startsOver) attempt = 0;
      } catch (err) {
        // The machine refused a piece for a file of another size: a late one came in between.
        const late = entry.unsure && !job.startsOver && err?.code === 'conflict';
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
    if (!entry.name) Object.assign(entry, { name: await place(job, entry, dir, name), part: null, maybe: null });
    const path = joinFilePath(dir, entry.name);
    if ((await hasSize(job, path, entry.file.size)) !== false) return entry.name;
    entry.name = null;
    throw notWhole();
  }

  /** Sends one file, when one of the few places for it is free. */
  async function send(job, entry, dir, name) {
    entry.dir = dir;
    try {
      checkpoint(job);
      await takePlace(job, entry);
      const small = entry.file.size <= SMALL_FILE_BYTES && bytesIn(name) <= MAX_WRITE_NAME_BYTES;
      const sent = small ? sendSmall : sendLarge;
      entry.name = await sent(job, entry, dir, name);
      entry.done = true;
    } catch (err) {
      if (goesOnLater(job, err)) throw err;
      await settle(job, entry);
      if (!entry.done) throw err;
    } finally {
      leavePlace(entry);
    }
    progress(job, entry, entry.file.size);
  }

  /** After a pause or a lost connection the partial file stays, so that Resume goes on from there. */
  const goesOnLater = (job, err) => !job.cancelled && (err === PAUSED || isLost(err));

  /**
   * Takes the partial file of an `entry` that goes no further away, and finds out whether it had
   * arrived when the answer to its last step was lost. `maybe` stays where nobody can tell.
   */
  async function settle(job, entry) {
    const { part, maybe, file } = entry;
    if (entry.done || !(part || isUnsure(entry))) return;
    const look = job.look ?? AbortSignal.timeout(LOOK_TIMEOUT_MS);
    entry.part = null;
    let there = Boolean(entry.name);
    try {
      if (part) {
        there = (await takeAway(job, entry, part, look)) && Boolean(maybe);
      } else if (!there && maybe && jobs.includes(job)) {
        // Of a folder without its partial one, nobody can tell whose it is.
        there = file ? await holds(job, joinFilePath(entry.dir, maybe), await read(job, file, file, look), file.size, look) : undefined;
      }
    } catch (err) {
      there = undefined;
      if (part && isLost(err) && jobs.includes(job)) removeLater(job, part);
    }
    if (there) Object.assign(entry, { name: entry.name || maybe, done: true });
    else if (there === false) entry.maybe = null;
    entry.sent = entry.done ? file?.size : 0;
  }

  /**
   * Whether `part` was gone already, which means that it has its name. A role that may not remove it
   * leaves it behind under another hidden name: a late request to name it finds nothing any more.
   */
  async function takeAway(job, entry, part, look) {
    try {
      await tool(job, 'fs.remove', { path: part }, look).catch((err) => {
        if (err?.code !== 'denied' || !entry.maybe) throw err;
        return tool(job, 'fs.move', { from: part, to: partIn(entry.dir), overwrite: false }, look);
      });
      return false;
    } catch (err) {
      if (err?.code === 'not_found') return true;
      throw err;
    }
  }

  /** Asks for the removal of `part` until the machine answers. Nobody waits for that. */
  async function removeLater(job, part) {
    for (let attempt = 0; attempt < MAX_REMOVE_TRIES && jobs.includes(job); attempt += 1) {
      await wait(RETRY_DELAYS_MS[Math.min(attempt, RETRY_DELAYS_MS.length - 1)]);
      const err = await tool(job, 'fs.remove', { path: part }, AbortSignal.timeout(CALL_TIMEOUT_MS)).then(() => null, (error) => error);
      if (!isLost(err)) return;
    }
  }

  /** The system of the machine. Undefined when a role may not know. */
  async function systemOf(job) {
    return (await ask(job, 'meta.version', {}).catch(unlessDenied(undefined)))?.os || undefined;
  }

  /**
   * Gives what the machine could not store another name. Above all Windows reads a backslash as a
   * separator, so `..\` would lead out of the chosen folder. To other systems it is a character like
   * any other, and there it stays.
   */
  async function makeNamesSafe(job) {
    const { group } = job;
    const names = [...group.files, ...(group.dirs || [])].flatMap(({ parts }) => parts);
    if (!job.allowed && [group.name, ...names].some((name) => windowsName(name) !== name)) {
      // A role may hide which system it is. Then the names have to be safe on any.
      if (['windows', undefined].includes(await systemOf(job))) job.allowed = windowsName;
      checkpoint(job);
    }
    if (job.allowed) group.name = job.allowed(group.name);
    nameInside(job);
  }

  /**
   * Gives each file and folder inside a folder its name there. `a\b` and `a_b` in one folder stay
   * two, as two folders of one name would become one. So do `A` and `a` where the disk `merges` them.
   * `alike` says whether there are such names.
   */
  function nameInside(job) {
    const { files, dirs = [] } = job.group;
    const { allowed, merges } = job;
    const paths = [...files, ...dirs].map(({ parts }) => parts);
    const pathTo = (parts, i, name = parts[i]) => [...parts.slice(0, i), name].join('/');
    const key = (parts, i, name = parts[i]) => pathTo(parts, i, name.toLowerCase().toUpperCase().normalize('NFC'));
    const taken = new Map();
    job.alike = false;
    for (const parts of paths) {
      parts.forEach((_, i) => {
        if (!taken.has(key(parts, i))) taken.set(key(parts, i), pathTo(parts, i));
        else if (taken.get(key(parts, i)) !== pathTo(parts, i)) job.alike = true;
      });
    }
    const names = new Map();
    paths.forEach((parts, at) => {
      const source = [...parts];
      source.forEach((part, i) => {
        const inner = { folder: i < source.length - 1 || at >= files.length };
        const safe = allowed ? allowed(part) : part;
        const from = pathTo(source, i);
        if (numberedName(safe, 1, inner) === part && !(merges && taken.get(key(source, i)) !== from)) return;
        for (let number = 1; !names.has(from); number += 1) {
          const name = numberedName(safe, number, inner);
          if (taken.has(key(source, i, name))) continue;
          taken.set(key(source, i, name), from);
          names.set(from, name);
        }
        parts[i] = names.get(from);
      });
    });
  }

  /** Whether the disk with the folder `path` takes names for the same that differ only in case. */
  async function mergesNames(job, path) {
    const system = await systemOf(job);
    if (system === 'windows' || system === 'macos') return true;
    // Such a disk may be in any machine. Where nobody can tell, the names have to be safe on any.
    return (await isFolder(job, path.replace(/[^/\\]+$/, (name) => name.toUpperCase()))) ?? true;
  }

  /**
   * Makes the folder under a name nobody else has before it takes its own. Whether a folder that is
   * already there is the one a lost answer was about could not be told otherwise.
   */
  async function makeRoot(job) {
    const { root, group } = job;
    if (!root.part) Object.assign(root, { part: partIn(job.dir), number: 1, maybe: null, name: null, done: false });
    if (!root.maybe) {
      await ask(job, 'fs.mkdir', { path: root.part, parents: false }).catch((err) => {
        if (err?.code !== 'exists') throw err;
      });
      if (job.alike && (await mergesNames(job, root.part))) {
        job.merges = true;
        nameInside(job);
      }
    }
    openRoot(job, await takeName(job, root, job.dir, group.name, { folder: true }));
  }

  function openRoot({ root, dir, item }, name) {
    Object.assign(root, { path: joinFilePath(dir, name), part: null, maybe: null });
    Object.assign(item, { name, path: root.path });
  }

  /** Takes back that `entry` was sent, so that it is sent from its start. */
  function sendAgain(job, entry) {
    Object.assign(entry, notSent());
    progress(job, entry, 0);
  }

  /** What is missing of a folder of which something arrived. Null when none or all of it did. */
  function unsentOf({ group: { files, dirs = [] }, root, unsentNames }) {
    const total = files.length + dirs.length;
    const count = total - files.filter((entry) => entry.done).length - root.made.size;
    const some = files.length > 0 ? files.some((entry) => entry.done) : count < total;
    return some && count > 0 ? { names: unsentNames, count, total } : null;
  }

  /** What a person reads of an upload that ended before all of it was known to be there. */
  function leftOf(job) {
    const { group, root } = job;
    const unsent = unsentOf(job);
    const unsureDir = (unsent || group.files.length === 0) && (root.unsure || (!root.path && Boolean(root.maybe)));
    // All of it was sent, and only the last look at it failed.
    return { unsent, unsure: group.files.some(isUnsure) || unsureDir || isWhole(job) };
  }

  const isWhole = ({ group: { folder, files, dirs = [] }, root }) =>
    files.every((entry) => entry.done) && (!folder || (Boolean(root.path) && root.made.size === dirs.length));

  async function sendFolder(job) {
    const { root } = job;
    if (root.path && (await sizeOnDisk(job, root.path).catch(unlessDenied(0))) === null) {
      // Someone removed the folder since. What was sent went with it.
      root.path = null;
      root.made.clear();
      root.unsure = false;
      for (const entry of job.group.files) sendAgain(job, entry);
    }
    if (!root.path) await makeRoot(job);
    const made = new Map();
    const folderFor = (parts) => {
      checkpoint(job);
      const path = parts.reduce(joinFilePath, root.path);
      if (parts.length > 0 && !made.has(path)) made.set(path, ask(job, 'fs.mkdir', { path, parents: true }));
      return Promise.resolve(made.get(path)).then(() => path);
    };
    const { files, dirs, source } = job.group;
    const refused = [];
    const reasons = new Set();
    let inARow = 0;
    let stopped = null;
    /** Runs `act` for one of the files or folders. That one is refused does not stop the others. */
    const attempt = async (path, act) => {
      try {
        await act();
        inARow = 0;
      } catch (err) {
        if (stopsAll(err)) {
          stopped ??= err;
          return;
        }
        refused.push({ path: [source, ...path].join('/'), err });
        // A file this device cannot read says nothing about the machine, and all files of a folder
        // that was refused share its answer.
        if (!err?.named && !reasons.has(err)) inARow += 1;
        reasons.add(err);
      }
    };
    const eachOf = async (list, act, most = MAX_REFUSALS_IN_A_ROW) => {
      const left = [...list];
      const worker = async () => {
        while (!stopped && inARow < most && left.length > 0) await act(left.shift());
      };
      await Promise.all(Array.from({ length: PARALLEL }, worker));
      if (stopped) throw stopped;
    };
    const sendAll = (entries) =>
      eachOf(entries, (entry) =>
        attempt(entry.source, async () => {
          await send(job, entry, await folderFor(entry.parts.slice(0, -1)), entry.parts.at(-1));
        }),
      );
    for (const dir of dirs) {
      await attempt(dir.source, async () => {
        checkpoint(job);
        // Made before a pause or a failure, and it may be gone since. Undefined when nobody can tell.
        const there = root.made.has(dir) && (await isFolder(job, dir.parts.reduce(joinFilePath, root.path)));
        if (there) return;
        checkpoint(job);
        root.made.delete(dir);
        await folderFor(dir.parts).catch((err) => {
          root.unsure ||= err.unsure || stopsAll(err) || there === undefined;
          throw err;
        });
        root.made.add(dir);
      });
      if (stopped) throw stopped;
    }
    // Sent before a pause or a failure, and it may be gone since. What is new goes first.
    const earlier = new Map();
    for (const entry of files.filter((each) => each.done)) {
      const dir = entry.parts.slice(0, -1).reduce(joinFilePath, root.path);
      if (!earlier.has(dir)) earlier.set(dir, []);
      earlier.get(dir).push(entry);
    }
    await sendAll(files.filter((entry) => !entry.done));
    const gone = [];
    await eachOf([...earlier], async ([dir, entries]) => {
      try {
        gone.push(...(await missingFrom(job, dir, entries)));
      } catch (err) {
        stopped ??= err;
      }
    }, Infinity);
    for (const entry of gone) sendAgain(job, entry);
    await sendAll(gone);
    if (refused.length === 0) return;
    const byMachine = refused.filter((each) => !each.err?.named);
    job.refused = byMachine.map((each) => each.path);
    const gaveUp = inARow >= MAX_REFUSALS_IN_A_ROW;
    const { path, err } = gaveUp ? byMachine.at(-1) : refused[0];
    const unsent = unsentOf(job);
    // Trying again helps as long as one of them can still be read.
    const reason = byMachine.length > 0 ? undefined : err.reason;
    // Nothing of it arrived, so the reason is not about this one file.
    if (!unsent) throw err.reason === reason ? err : { ...err, reason };
    if (!gaveUp) job.unsentNames = refused.map((each) => each.path);
    if (gaveUp || (unsent.count === 1 && err?.named)) throw err;
    const more = unsent.count > 1 ? ` and ${unsent.count - 1} more` : '';
    throw { code: 'failed', message: `${path}${more} could not be sent.`, hint: err?.message || null, reason };
  }

  /** Those of `entries` that are no longer in `dir`, which is read once and not once for each. */
  async function missingFrom(job, dir, entries) {
    const sizes = new Map();
    try {
      for (let offset = 0, more = true; more; ) {
        checkpoint(job);
        const page = await ask(job, 'fs.list', { path: dir, limit: 5_000, ...(offset > 0 && { offset }) });
        for (const { name, size } of page?.entries || []) sizes.set(name, size);
        offset += page?.entries?.length || 0;
        more = Boolean(page?.truncated && page.entries?.length);
      }
    } catch (err) {
      if (err?.code === 'not_found') return entries;
      if (stopsAll(err)) throw err;
      // An older machine or a role that may not list. Then each file is asked for.
    }
    const missing = [];
    for (const entry of entries) {
      if (sizes.get(entry.name) === entry.file.size) continue;
      checkpoint(job);
      // A disk may list a name in another spelling of the same letters.
      if ((await hasSize(job, joinFilePath(dir, entry.name), entry.file.size)) === false) missing.push(entry);
    }
    return missing;
  }

  /** Settles all of a `job` that goes no further. */
  async function removeParts(job) {
    const { root, group, item } = job;
    await Promise.all([root, ...group.files].map((entry) => settle(job, entry)));
    if (root.done && !root.path) openRoot(job, root.name);
    item.bytes_done = bytesSent(job);
  }

  async function sendOnce(job) {
    job.unsentNames = [];
    job.refused = [job.group.name];
    await makeNamesSafe(job);
    if (job.group.folder) await sendFolder(job);
    else await send(job, job.group.files[0], job.dir, job.group.name);
  }

  /** Whether only names a disk in a format of Windows refuses were refused, and none was taken. */
  function refusesOddNames({ allowed, refused, root, group }, err) {
    if (allowed || err?.named || !['failed', 'invalid_args'].includes(err?.code)) return false;
    if (refused.length === 0 || !refused.every(isOdd)) return false;
    return !(root.path && isOdd(group.name)) && !group.files.some((entry) => entry.done && isOdd(entry.source.join('/')));
  }

  async function run(job) {
    try {
      job.rateFrom = { at: now(), bytes: job.item.bytes_done };
      setState(job, 'running');
      try {
        await sendOnce(job);
      } catch (err) {
        if (!refusesOddNames(job, err)) throw err;
        job.allowed = diskName;
        await sendOnce(job);
      }
      finish(job);
    } catch (err) {
      const stays = goesOnLater(job, err);
      if (!stays) await removeParts(job);
      if (!stays && (job.cancelled || isWhole(job))) {
        finish(job);
        return;
      }
      // Before anyone hears of it: whoever does may ask to resume.
      job.started = false;
      if (err === PAUSED) setState(job, job.paused ? 'paused' : 'queued');
      // A lost answer names no machine.
      else setState(job, 'failed', { error: isLost(err) ? { ...err, machine: job.item.machine } : err, ...leftOf(job) });
    }
  }

  /** Ends an upload as done, also one that was cancelled when everything was there already. */
  function finish(job) {
    const { group, item } = job;
    job.started = false;
    if (!isWhole(job)) {
      setState(job, 'cancelled', leftOf(job));
      return;
    }
    const [{ name } = {}] = group.files;
    if (!group.folder) Object.assign(item, { name, path: joinFilePath(job.dir, name) });
    const renamed = group.folder ? renamedIn(group) : [];
    setState(job, 'done', { bytes_done: item.bytes_total, ...(renamed.length > 0 && { renamed }) });
  }

  function pump() {
    const silent = silentMachines();
    const active = jobs.filter((job) => job.started && !job.item.waiting).length;
    const next = jobs.filter(({ item, started }) => item.state === 'queued' && !started && !silent.has(item.machine));
    for (const job of next.slice(0, Math.max(0, PARALLEL - active))) {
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
        root: { dir: dir || '~', path: null, part: null, maybe: null, unsure: false, made: new Set() },
        startsOver: false,
        paused: false,
        cancelled: false,
        started: false,
        waiting: [],
        calls: new Map(),
        stop: new AbortController(),
        look: null,
        rateFrom: null,
        allowed: null,
        merges: false,
        alike: false,
        unsentNames: [],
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
          waiting: false,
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
      wakeUp(job);
    } else if (action === 'resume' && (state === 'paused' || state === 'failed')) {
      job.paused = false;
      setState(job, job.started ? 'running' : 'queued', { pausedReason: undefined, finished: null });
      wakeUp(job);
      pump();
    } else if (action === 'cancel' && state !== 'cancelling' && (!TERMINAL.has(state) || state === 'failed')) {
      job.cancelled = true;
      setState(job, 'cancelling');
      stopNow(job);
      if (!job.started) {
        await removeParts(job);
        finish(job);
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
        stopNow(job);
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
