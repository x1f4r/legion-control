// Files handed to the page from outside: dropped on it or pasted. They take the same way as a share
// on a phone or a drop on the desktop app's window: the share screen asks where to, and the upload
// queue sends them.

import { parseRoute } from '../lib/route.js';
import { groupUploads } from './uploads.js';

const sizeOf = (group) => group.files.reduce((sum, { file }) => sum + file.size, 0);

export function createIncoming({
  uploads,
  hash = () => window.location.hash,
  mayNotify = () => window.Notification?.permission === 'granted',
}) {
  const watchers = new Set();
  let held = null;
  let sequence = 0;
  let drops = 0;

  const uploadsOf = async ({ sent }) => (await uploads.transfers()).filter((item) => sent?.ids.includes(item.id));

  const notHeld = () => ({ code: 'not_found', message: 'These files are no longer held.', hint: null });

  /** Lets go of what is held, and returns it. Nothing more of it is sent. */
  function letGo() {
    const last = held;
    held = null;
    if (last) last.gone = true;
    return last;
  }

  /**
   * Holds `files` and shows the share screen, which also names what was `unread`. A share already
   * being sent goes on by itself.
   */
  function offer(files, unread = []) {
    const groups = groupUploads(files);
    if (groups.length === 0 && unread.length === 0) return;
    held = { id: `web-${(sequence += 1)}`, files, unread, groups, sent: null, gone: false, open: parseRoute(hash()) };
    for (const watcher of watchers) watcher();
  }

  /**
   * For files that are still being read: returns what takes them once they are. It takes nothing
   * any more after a later drop, or once whoever dropped them is no longer signed in.
   */
  function expect() {
    const mine = (drops += 1);
    return (files, unread) => mine === drops && offer(files, unread);
  }

  const share = {
    // Their person's own, not what another app gave away.
    ownFiles: true,
    // Nothing is sent without the page.
    mustStayOpen: true,

    async pending() {
      if (!held) return null;
      const { id, groups, unread, sent, open } = held;
      // Files dropped while a folder is open are most likely meant for it.
      const folder = open.section === 'files' && open.view === 'folder' && open.machine && open.path;
      return {
        id,
        kind: 'files',
        count: groups.length,
        totalBytes: groups.reduce((sum, group) => sum + sizeOf(group), 0),
        sizeKnown: true,
        items: groups.map((group) => ({
          name: group.name,
          size: sizeOf(group),
          mime: group.folder ? null : group.files[0].file.type || null,
          ...(group.folder && { folder: true }),
        })),
        textPreview: null,
        saveName: null,
        skipped: unread.length,
        unread,
        truncated: false,
        shortcutMachine: folder ? open.machine : null,
        shortcutDir: folder ? open.path : null,
        sent: sent ? { ...sent } : null,
      };
    },

    async send({ id, machine, dir } = {}) {
      if (held?.id !== id) throw notHeld();
      // Another drop may take the place of this share while it waits below.
      const sending = held;
      const again = sending.sent?.machine === machine && sending.sent.dir === dir;
      const items = await uploadsOf(sending);
      if (sending.gone) throw notHeld();
      const unfinished = items.filter(({ state }) => (again ? state === 'failed' : state !== 'done'));
      await Promise.all(unfinished.map(({ id: each }) => uploads.transferControl(each, again ? 'resume' : 'cancel')));
      if (sending.gone) throw notHeld();
      if (!again) {
        const { ids, batch } = await uploads.upload({ machine, dir, files: sending.files });
        sending.sent = { batch, machine, dir, ids };
      }
      const { ids, batch } = sending.sent;
      return { batch, ids, count: ids.length, notifications: mayNotify() };
    },

    async discard(id) {
      if (held?.id !== id) return;
      const items = await uploadsOf(letGo());
      // A folder that arrived in part stays listed as that, and can still be tried again.
      const left = items.filter((item) => !item.unsent && item.state !== 'done' && item.state !== 'cancelled');
      // All at once: while one waits for its machine, the others would go on.
      await Promise.all(left.map((item) => uploads.transferControl(item.id, 'cancel')));
    },

    watch(listener) {
      watchers.add(listener);
      return () => watchers.delete(listener);
    },
  };

  // `clear` is for when whoever handed the files over is no longer signed in.
  function clear() {
    drops += 1;
    letGo();
  }

  /** Whether `batch` is the share still held here, whose Retry needs its uploads listed. */
  const holds = (batch) => held?.sent?.batch === batch;

  return { share, offer, expect, clear, holds };
}
