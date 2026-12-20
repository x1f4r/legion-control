// When someone last used the app: one timestamp from passive input listeners, nothing else.
//
// The Overview poller reads it to slow down for a window nobody is looking at. It is mounted only
// while an Overview is on screen.

export const ATTENTION_EVENTS = ['pointerdown', 'keydown', 'wheel', 'scroll', 'touchstart'];

export function createAttentionTracker({
  target = typeof window === 'undefined' ? null : window,
  now = () => Date.now(),
} = {}) {
  let lastInputAt = now();
  let mounted = false;
  const listeners = new Set();

  function onInput() {
    lastInputAt = now();
    for (const fn of listeners) {
      try {
        fn(lastInputAt);
      } catch {
        // One listener's failure must not stop the others.
      }
    }
  }

  const options = { passive: true, capture: true };

  function start() {
    if (mounted || !target || typeof target.addEventListener !== 'function') return;
    mounted = true;
    for (const type of ATTENTION_EVENTS) target.addEventListener(type, onInput, options);
  }

  function stop() {
    if (!mounted) return;
    mounted = false;
    for (const type of ATTENTION_EVENTS) target.removeEventListener(type, onInput, options);
  }

  return {
    start,
    stop,
    lastInputAt: () => lastInputAt,
    subscribe(fn) {
      if (typeof fn !== 'function') return () => {};
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
  };
}
