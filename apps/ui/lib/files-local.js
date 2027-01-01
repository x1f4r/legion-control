// Move and copy within one machine: the machine does it itself, at once, with no transfer.

import { baseFileName, buildTransferDestination, folderDisplayName, isUnixPath, localSendResultToast, parentFilePath } from './files.js';

/**
 * Moves or copies `items` into `targetDir` on `machine`, one after another, and tells the folders
 * that changed. Resolves only once the machine has answered for every item, with what happened and
 * the words that say so.
 */
export async function sendWithinMachine({
  machine,
  items,
  targetDir,
  isMove,
  link,
  capsStore = null,
  folderChanges = null,
  folderName = null,
  technical = false,
  deviceNoun = 'device',
}) {
  const toolName = isMove ? 'fs.move' : 'fs.copy';
  const reason = isMove ? 'move' : 'copy';
  const call = (args) =>
    capsStore ? capsStore.call(toolName, args, { on: machine }) : link.call(toolName, args, { on: machine });
  const touchedSources = new Set();
  const attempted = [];
  const skipped = [];
  const moved = [];
  let done = 0;
  let error = null;

  for (let idx = 0; idx < items.length; idx += 1) {
    const item = items[idx];
    const to = buildTransferDestination(targetDir, item.path);
    const name = item.name || baseFileName(to);
    if (to === item.path) {
      skipped.push(name);
      continue;
    }
    attempted.push(name);
    try {
      await call({ from: item.path, to });
    } catch (err) {
      error ||= err;
      continue;
    }
    done += 1;
    const sourceDir = parentFilePath(item.path) || '~';
    if (isMove) {
      moved.push({ from: item.path, to, kind: item.kind || 'file' });
      touchedSources.add(sourceDir);
    }
    if (idx < items.length - 1 && folderChanges) {
      folderChanges.changed(machine, targetDir, { throttle: true, reason });
      if (isMove) folderChanges.changed(machine, sourceDir, { throttle: true, reason });
    }
  }

  if (done > 0 && folderChanges) {
    folderChanges.changed(machine, targetDir, { throttle: false, reason });
    for (const dir of touchedSources) folderChanges.changed(machine, dir, { throttle: false, reason });
  }

  return {
    isMove,
    moved,
    done,
    ...localSendResultToast({
      isMove,
      folderName: folderName || folderDisplayName(targetDir, { technical }),
      attempted,
      skipped,
      done,
      error,
      technical,
      deviceNoun,
    }),
  };
}

/**
 * Whether dropping `items` on the folder at `target` can do anything: not onto themselves, not
 * into something inside them, and not where they already are.
 */
export function canDropInto(target, items) {
  if (!target || !items?.length) return false;
  return items.every((item) => {
    const inside = target === item.path || target.startsWith(`${item.path}/`)
      || (!isUnixPath(item.path) && target.startsWith(`${item.path}\\`));
    return !inside && parentFilePath(item.path) !== target;
  });
}
