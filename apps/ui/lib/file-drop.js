// Files and folders dropped on the page or pasted into it, for the browser door. The desktop apps
// get theirs from the system instead, with paths a page never sees.

/** Whether a drag or a paste carries files. Text, links and rows of Legion itself do not count. */
export function carriesFiles(transfer) {
  return Array.from(transfer?.types || []).includes('Files');
}

const entryFile = (entry) => new Promise((resolve, reject) => entry.file(resolve, reject));
const entryBatch = (reader) => new Promise((resolve, reject) => reader.readEntries(resolve, reject));

async function readEntry(entry, parent, out) {
  const path = `${parent}${entry.name}`;
  try {
    if (entry.isFile) {
      out.files.push({ file: await entryFile(entry), path });
      return;
    }
    const reader = entry.createReader();
    const before = out.files.length;
    // A reader hands out at most a hundred entries at a time, and an empty batch at the end.
    for (let batch = await entryBatch(reader); batch.length > 0; batch = await entryBatch(reader)) {
      for (const child of batch) await readEntry(child, `${path}/`, out);
    }
    if (out.files.length === before) out.files.push({ path: `${path}/` });
  } catch {
    out.unread.push(path);
  }
}

/**
 * Everything in a drop or paste: `files` as `link.upload` takes them, `{ file, path }` with the path
 * relative to what was dropped and `{ path }` alone for an empty folder, and the paths left `unread`.
 */
export async function readFiles(transfer) {
  // The browser empties the transfer when the event ends, so take hold of it all before waiting.
  const held = Array.from(transfer?.items || [])
    .filter((item) => item.kind === 'file')
    .map((item) => ({ entry: item.webkitGetAsEntry?.(), file: item.getAsFile() }));
  const out = { files: [], unread: [] };
  for (const { entry, file } of held) {
    if (entry?.isDirectory) await readEntry(entry, '', out);
    else if (file) out.files.push({ file, path: file.name });
    else if (entry) out.unread.push(entry.name);
  }
  return out;
}

const EDITABLE = 'input, textarea, select, [contenteditable]';

/**
 * Watches for files dropped on the page or pasted outside a text field. `expect()` is called at
 * once and returns what takes the files when they are read, which a large folder needs time for.
 */
export function watchFiles(expect, { win = window } = {}) {
  const root = win.document.documentElement;
  const take = (transfer) => {
    const onFiles = expect();
    readFiles(transfer).then(({ files, unread }) => onFiles(files, unread));
  };
  win.addEventListener('dragover', (event) => {
    if (!carriesFiles(event.dataTransfer)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'copy';
    root.toggleAttribute('data-files-over', true);
  });
  win.addEventListener('dragleave', (event) => {
    if (!event.relatedTarget) root.toggleAttribute('data-files-over', false);
  });
  win.addEventListener('drop', (event) => {
    root.toggleAttribute('data-files-over', false);
    if (!carriesFiles(event.dataTransfer)) return;
    // Otherwise the browser opens the file in place of Legion.
    event.preventDefault();
    take(event.dataTransfer);
  });
  win.addEventListener('paste', (event) => {
    if (!carriesFiles(event.clipboardData) || event.target?.closest?.(EDITABLE)) return;
    event.preventDefault();
    take(event.clipboardData);
  });
}
