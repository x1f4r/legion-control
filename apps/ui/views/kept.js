// Work that outlives the screen that shows it. An update or a clone goes on while the person looks
// at something else, so what it does and what came of it cannot live in the screen.

import { useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';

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

const readers = new Set();

/** Has every open screen that shows something of `machine` read it again. */
export const readAgain = (machine) => Promise.allSettled([...readers].map((read) => read(machine)));

/** `read(machine)` is called once something on a machine was changed from anywhere in the app. */
export function useReadAgain(read) {
  const latest = useRef(read);
  latest.current = read;
  useLayoutEffect(() => {
    const reader = async (machine) => latest.current(machine);
    readers.add(reader);
    return () => {
      readers.delete(reader);
    };
  }, []);
}

const changes = keepState();
const ALL = 'all';

/**
 * Does `work`, which changes something on `machine`, and has the open screens read it again, however
 * it ended. Until they have, `useChanges` says what is `doing` under `id`, also on a screen that was
 * left and opened again. What `work` gives is there once they have read, what it throws at once.
 */
export async function change(machine, id, work, doing = true) {
  const key = `${machine} ${id}`;
  const mine = { doing };
  const settle = () =>
    readAgain(machine).then(() => {
      // Someone quick has tried again by now, and that still runs.
      if (changes.get(ALL)[key] === mine) changes.patch(ALL, { [key]: null });
    });
  changes.patch(ALL, { [key]: mine });
  let result;
  try {
    result = await work();
  } catch (error) {
    settle();
    throw error;
  }
  await settle();
  return result;
}

/** `(machine, id)`: what `change` is doing there, or null. */
export function useChanges() {
  const now = changes.use(ALL, () => true);
  return (machine, id) => now[`${machine} ${id}`]?.doing || null;
}

/** Says at the edge of the window how something ended that no screen shows any more (`unsure`: nobody knows). */
export function sayLate(title, error = null) {
  window.dispatchEvent(new CustomEvent('legion:late', { detail: { title: error?.unsure ? '' : title, error } }));
}
