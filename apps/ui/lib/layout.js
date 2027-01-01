// Which of the two layouts shows. They build a screen in different places, so a change of layout
// takes with it what is open and what is typed. It therefore waits until nothing would be lost.

import { useEffect, useLayoutEffect, useState } from '../vendor/preact-htm.js';

/** A list beside its detail from here on, as in the style sheets. */
const WIDE_PX = 820;
const LOOK_AGAIN_MS = 200;
const OPEN = '.scrim, dialog[open], [data-hold]';
const TYPED = 'form:not(.prompt), [data-typed]';

/** True for the wide layout, false for the phone's. `width` is that of the window. */
export function useWide(width) {
  const fits = width >= WIDE_PX;
  const [wide, setWide] = useState(fits);
  const [typed] = useState(() => new Set());

  useEffect(() => {
    const onInput = (e) => {
      if (e.target.closest?.(TYPED)) typed.add(e.target);
    };
    window.addEventListener('input', onInput, true);
    return () => window.removeEventListener('input', onInput, true);
  }, []);

  useLayoutEffect(() => {
    if (fits === wide) return undefined;
    const change = () => {
      for (const field of typed) if (!field.isConnected) typed.delete(field);
      if (!document.querySelector(OPEN) && ![...typed].some((field) => field.value.trim())) setWide(fits);
    };
    change();
    const timer = window.setInterval(change, LOOK_AGAIN_MS);
    return () => window.clearInterval(timer);
  }, [fits, wide]);

  return wide;
}
