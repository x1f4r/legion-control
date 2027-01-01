// WebView2 and WebKitGTK bring the habits of the browser they come from: keys that reload, print or
// save the page, and a menu that offers the same. In the app they would throw away what is open.

const MENU_KEEPS = 'input, textarea, select, a[href], img, video, audio, [contenteditable]';

/** True for a key press that only means something to a browser. */
export function isBrowserKey(event) {
  if (!event || event.defaultPrevented || event.altKey) return false;
  const key = String(event.key || '').toLowerCase();
  if (key === 'f5' || key === 'browserrefresh') return true;
  return Boolean(event.ctrlKey || event.metaKey) && ['r', 'p', 's'].includes(key);
}

/** True where the system's menu has nothing to offer but the browser's own commands. */
export function isBareMenu(target, selectedText = '') {
  return !selectedText && !target?.closest?.(MENU_KEEPS);
}

/** Keeps the page an app. Called once, by the app link on a desktop system. */
export function dropBrowserHabits(win = window) {
  win.addEventListener('keydown', (event) => {
    if (isBrowserKey(event)) event.preventDefault();
  });
  win.addEventListener('contextmenu', (event) => {
    if (isBareMenu(event.target, String(win.getSelection?.() || ''))) event.preventDefault();
  });
}
