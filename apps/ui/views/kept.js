// Work that outlives the screen that shows it. An update or a clone goes on while the person looks
// at something else, so what it does and what came of it cannot live in the screen.

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';

/** How long a form waits for a machine's answer before it can be closed without one. */
const SLOW_MS = 3000;

/** Whether what a sheet is `busy` with takes long, so that it can be closed meanwhile. */
export function useSlow(busy) {
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    if (!busy) return undefined;
    const timer = window.setTimeout(() => setSlow(true), SLOW_MS);
    return () => {
      window.clearTimeout(timer);
      setSlow(false);
    };
  }, [busy]);
  return Boolean(busy) && slow;
}

/**
 * What a sheet sends to a machine, one thing at a time. The sheet waits for the answer, and can be
 * closed once that takes long (`slow`). From then on the edge of the window says that it still goes
 * on and, should it fail, why.
 */
export function useSending() {
  const [busy, setBusy] = useState(false);
  const slow = useSlow(busy);
  const [error, setError] = useState(null);
  const isOpen = useRef(true);
  const sent = useRef(null);
  useLayoutEffect(() => () => {
    isOpen.current = false;
    // What closes its sheet itself, or is over in a moment, needs no word.
    window.setTimeout(() => sent.current && sayWhile(sent.current.doing, sent.current.answer.catch(() => {})), 400);
  }, []);
  return {
    busy,
    slow,
    error,
    setError,
    isOpen: () => isOpen.current,
    /** `{ result }` of `work`, or null when it failed. `doing` names it for when the sheet is gone. */
    async send(doing, work) {
      if (sent.current) return null;
      setBusy(true);
      setError(null);
      const answer = (async () => work())();
      sent.current = { doing, answer };
      try {
        return { result: await answer };
      } catch (err) {
        if (isOpen.current) setError(err);
        else sayLate(doing, err);
        return null;
      } finally {
        sent.current = null;
        setBusy(false);
      }
    },
  };
}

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

/**
 * `useState` for what a machine last said, which `store` keeps under `key`: opened again, a screen
 * begins with it and not empty, so nothing moves while the machine is asked again.
 */
export function useLastSaid(store, key, unknown) {
  const [, count] = useState(0);
  const last = () => (store.has(key) ? store.get(key) : unknown);
  const isOpen = useRef(true);
  useLayoutEffect(() => () => {
    isOpen.current = false;
  }, []);
  const say = useCallback(
    (next) => {
      // What reaches a screen that was left may be older than what the next one knows.
      if (!isOpen.current) return;
      store.set(key, typeof next === 'function' ? next(last()) : next);
      count((n) => n + 1);
    },
    [store, key],
  );
  return [last(), say];
}

const readers = new Set();
const fleetAnswers = new Map();

/** What `useFleetRead` heard last, by `question` and then by machine. */
export function answersTo(question) {
  if (!fleetAnswers.has(question)) fleetAnswers.set(question, new Map());
  return fleetAnswers.get(question);
}

/** Has every open screen that shows something of `machine` read it again. */
export function readAgain(machine) {
  for (const answers of fleetAnswers.values()) answers.delete(machine);
  return Promise.allSettled([...readers].map((read) => read(machine)));
}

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
 * left and opened again. Who called this does not wait for them: what was done is done.
 */
export async function change(machine, id, work, doing = true) {
  const key = `${machine} ${id}`;
  const mine = { doing };
  changes.patch(ALL, { [key]: mine });
  try {
    return await work();
  } finally {
    readAgain(machine).then(() => {
      // Someone quick has tried again by now, and that still runs.
      if (changes.get(ALL)[key] === mine) changes.patch(ALL, { [key]: null });
    });
  }
}

/** `(machine, id)`: what `change` is doing there, or null. */
export function useChanges() {
  const now = changes.use(ALL, () => true);
  return (machine, id) => now[`${machine} ${id}`]?.doing || null;
}

/** Says something at the edge of the window, as no screen shows it any more: `message`, and the reason of `error`. */
export function say(message, error = null, until = null) {
  window.dispatchEvent(new CustomEvent('legion:late', { detail: { message, error, until } }));
}

/** The title over why something failed. `doing` names it: "Updating tower". When nobody knows (`unsure`), it is only that. */
export const failedTitle = (doing, error) => (error?.unsure ? doing : `${doing} did not work.`);

/** Says the same at the edge of the window. */
export const sayLate = (doing, error) => say(`${failedTitle(doing, error)}${error?.unsure ? ':' : ''}`, error);

/** Says what goes on until `answer` is there. */
export const sayWhile = (doing, answer) => say(`${doing}…`, null, answer);
