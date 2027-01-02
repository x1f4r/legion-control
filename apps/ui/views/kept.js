// Work that outlives the screen that shows it. An update or a clone goes on while the person looks
// at something else, so what it does and what came of it cannot live in the screen.

import { useLayoutEffect, useState } from '../vendor/preact-htm.js';

/** State by key, outside any screen. `use` shows it and redraws with every change. */
export function keepState() {
  const kept = new Map();
  const watchers = new Map();
  const get = (key) => kept.get(key) || {};
  return {
    get,
    patch(key, change) {
      kept.set(key, { ...get(key), ...change });
      for (const redraw of watchers.get(key) || []) redraw();
    },
    forget: (key) => kept.delete(key),
    /** Whether someone sees it. What nobody sees has to be said in another way. */
    watched: (key) => Boolean(watchers.get(key)?.size),
    /**
     * `isBusy(state)`: what came of finished work was read, and is forgotten on the way out. A change
     * of layout is none: the other one shows it at once.
     */
    use(key, isBusy = () => false) {
      const [, count] = useState(0);
      useLayoutEffect(() => {
        const redraw = () => count((n) => n + 1);
        watchers.set(key, (watchers.get(key) || new Set()).add(redraw));
        return () => {
          watchers.get(key).delete(redraw);
          window.setTimeout(() => {
            if (!watchers.get(key).size && !isBusy(get(key))) kept.delete(key);
          });
        };
      }, [key]);
      return get(key);
    },
  };
}

/** Says at the edge of the window how something ended that no screen shows any more (`unsure`: nobody knows). */
export function sayLate(title, error = null) {
  window.dispatchEvent(new CustomEvent('legion:late', { detail: { title: error?.unsure ? '' : title, error } }));
}
