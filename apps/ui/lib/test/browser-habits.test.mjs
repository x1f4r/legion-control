import assert from 'node:assert/strict';
import test from 'node:test';

import { dropBrowserHabits, isBrowserKey } from '../browser-habits.js';

test('keys that reload, print or save the page stay without effect in the app', () => {
  const pressed = (key, more = {}) => isBrowserKey({ key, ...more });
  for (const args of [
    ['F5'],
    ['F5', { ctrlKey: true }],
    ['BrowserRefresh'],
    ['r', { ctrlKey: true }],
    ['R', { ctrlKey: true, shiftKey: true }],
    ['p', { ctrlKey: true }],
    ['s', { ctrlKey: true }],
    ['r', { metaKey: true }],
  ]) assert.equal(pressed(...args), true, JSON.stringify(args));
  for (const args of [
    ['r'],
    ['F4'],
    ['k', { ctrlKey: true }],
    ['f', { ctrlKey: true }],
    ['c', { ctrlKey: true }],
    // AltGr arrives as Ctrl and Alt, and writes letters on some keyboards.
    ['s', { ctrlKey: true, altKey: true }],
    ['F5', { defaultPrevented: true }],
  ]) assert.equal(pressed(...args), false, JSON.stringify(args));
});

test('the menu of the browser opens only where it can do something', () => {
  const win = new EventTarget();
  let selected = '';
  win.getSelection = () => selected;
  dropBrowserHabits(win);
  const opens = (inside) => {
    const event = new Event('contextmenu', { cancelable: true });
    Object.defineProperty(event, 'target', { value: { closest: () => inside } });
    return win.dispatchEvent(event);
  };
  assert.equal(opens(null), false);
  assert.equal(opens({ tagName: 'INPUT' }), true);
  selected = 'legion ls';
  assert.equal(opens(null), true);
});
