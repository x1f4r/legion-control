// Dialogs and the address bar's history. An open sheet has an entry of its own, so Back (the
// system's gesture too) closes the sheet and not the screen under it.

/** Open sheets, oldest first: `{ id, close, hash }`. */
const open = [];
// Never the number of an entry an earlier load of the page left behind.
let lastId = Date.now();
let leaving = false;
// The address that took the place of others while a sheet lay over them, as the next song's does.
let moved = null;

const shownId = () => globalThis.window?.history.state?.legionDialog || 0;
const isOpen = (id) => open.some((d) => d.id === id);

function enter(dialog) {
  const state = { ...window.history.state, legionDialog: dialog.id, legionBelow: window.location.hash };
  // One sheet straight after another takes over the entry the first one left.
  if (shownId() && !isOpen(shownId())) window.history.replaceState(state, '');
  else window.history.pushState(state, '');
  dialog.hash = window.location.hash;
}

/** Steps over the entry of a sheet that is gone. Going back takes a moment, so only once at a time. */
function leaveStale() {
  if (leaving || !shownId() || isOpen(shownId())) return;
  leaving = true;
  window.history.back();
}

function onHash() {
  const from = window.history.state?.legionBelow;
  if (from !== undefined && (moved || from !== window.location.hash)) {
    moved = { from: [...(moved?.from || []), from], to: window.location.hash };
  }
}

/** What lies below a sheet still has the address from before. */
function bringDown() {
  if (moved?.from.includes(window.location.hash)) {
    window.history.replaceState(window.history.state, '', moved.to);
    for (const dialog of open) if (moved.from.includes(dialog.hash)) dialog.hash = moved.to;
  }
  if (window.history.state?.legionBelow === undefined) moved = null;
}

function onPop(event) {
  bringDown();
  const id = shownId();
  const wasLeaving = leaving;
  leaving = false;
  const above = open.filter((d) => d.id > id && d.hash === window.location.hash);
  if (id && !isOpen(id)) {
    event.stopImmediatePropagation();
    // Stepped back from a sheet onto what an earlier one left: the sheet closes all the same.
    if (!wasLeaving) for (const dialog of above.reverse()) dialog.close();
    leaveStale();
    return;
  }
  if (above.length === 0) return;
  event.stopImmediatePropagation();
  if (wasLeaving) {
    // This step was the one over a closed sheet. Sheets opened meanwhile stay and get theirs again.
    for (const dialog of above) enter(dialog);
    return;
  }
  for (const dialog of above.reverse()) dialog.close();
  // A sheet that stays, because it is busy or has something to say once, gets its entry back.
  window.setTimeout(() => {
    for (const dialog of above.reverse()) if (isOpen(dialog.id) && shownId() < dialog.id) enter(dialog);
  }, 50);
}

/**
 * Gives a sheet its history entry. Returns what to call when it goes. `step`: it is a further page of
 * something whose own entry someone else keeps, and that one goes with `leaveEntry`.
 */
export function openDialog(close, { step = false } = {}) {
  watchPops();
  const dialog = { id: ++lastId, close, step, hash: '' };
  enter(dialog);
  open.push(dialog);
  return () => {
    if (isOpen(dialog.id)) open.splice(open.indexOf(dialog), 1);
    // What closed the sheet may open the next one, or go to another screen.
    window.setTimeout(leaveStale);
  };
}

/** The entry of something that lies over a screen and keeps its history itself. */
export const pushOver = (state) => window.history.pushState({ ...state, legionBelow: window.location.hash }, '');

/** Gives up the entries of the steps on top, and says how many that were. */
export function dropSteps() {
  // A step that closed a moment ago may not have left its entry yet.
  let count = !leaving && shownId() && !isOpen(shownId()) ? 1 : 0;
  for (let top = open.at(-1); top?.step && (count > 0 || top.id === shownId()); top = open.at(-1)) {
    open.pop();
    count += 1;
  }
  // The caller goes back over them, in one go with its own entry.
  if (count > 0) leaving = true;
  return count;
}

/** Goes back over `count` entries someone keeps, and over the steps taken on top of them. */
export const leaveEntry = (count = 1) => window.history.go(-(count + dropSteps()));

function watchPops() {
  window.addEventListener('popstate', onPop, true);
  window.addEventListener('hashchange', onHash);
}

/** Skips entries that sheets left behind. Runs before the app's own listeners. */
export function watchDialogHistory() {
  watchPops();
  leaveStale();
}

/** Goes on once every sheet is closed and its entry is gone, which takes a moment. */
export function afterSheets(go, tries = 40) {
  if (tries > 0 && (leaving || open.length > 0 || shownId())) window.setTimeout(() => afterSheets(go, tries - 1), 25);
  else go();
}

/**
 * Leaves a screen that was only there for its sheet: back to where the person came from, or to
 * `href` when that is not part of Legion. The entry of the sheet goes first.
 */
export function leaveScreen(href) {
  afterSheets(() => {
    if ((window.navigation?.currentEntry?.index ?? 0) > 0) window.history.back();
    else window.location.replace(href);
  });
}

/** Leaves a screen whose sheet started something for the one that shows it. */
export const leaveScreenFor = (href) => afterSheets(() => goUp(href));

/** One level up. A parent the person came from is gone back to, so Back never leads down again. */
export function goUp(href) {
  const entries = window.navigation?.entries?.() || [];
  let at = (window.navigation?.currentEntry?.index ?? 0) - 1;
  // Legion opened without an address shows the machines.
  const hashOf = (entry) => (entry?.url ? new URL(entry.url).hash || '#/machines' : null);
  // A sheet's entry has the address of the screen below it.
  while (at >= 0 && hashOf(entries[at]) === (window.location.hash || '#/machines')) at -= 1;
  if (at >= 0 && hashOf(entries[at]) === href) window.history.go(at - window.navigation.currentEntry.index);
  else window.location.replace(href);
}
