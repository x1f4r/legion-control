// The keyboard's place. What has the focus can go: its row is removed, its button turns into another
// one, its screen is left. The browser then drops the focus, and the next Tab starts from the top.

const CONTROLS = 'a[href], button, input, select, textarea, summary, pre[tabindex="0"]';
const DIALOG = '[role="dialog"], dialog';
const SCREEN = '.scroll-container, .app';
/** After the screen had its own chance to place the focus. */
const WAIT_MS = 50;
const KEPT = 12;

const visible = (el) => el.isConnected && el.getClientRects().length > 0;
const usable = (el) => visible(el) && !el.matches(':disabled');
const keyOf = (el) =>
  [el.tagName, el.getAttribute('href') || '', el.getAttribute('aria-label') || el.textContent.trim()].join('|');

function describe(el) {
  const trail = [];
  for (let node = el; node.parentElement && !node.matches(SCREEN); node = node.parentElement) {
    trail.push({ parent: node.parentElement, beside: [node.nextElementSibling, node.previousElementSibling] });
  }
  return {
    el,
    hash: window.location.hash,
    key: keyOf(el),
    className: el.className,
    dialog: el.closest(DIALOG),
    list: el.closest('.list'),
    trail,
    near: trail[0]?.beside.filter((other) => other?.className === el.className).map(keyOf) || [],
  };
}

/** What may take the focus: nothing that removes, and no field that opens a phone's keyboard. */
function controlsIn(box, className) {
  const coarse = window.matchMedia('(pointer: coarse)').matches;
  const all = box ? [...(box.matches(CONTROLS) ? [box] : []), ...box.querySelectorAll(CONTROLS)] : [];
  return all.filter(
    (el) =>
      usable(el) &&
      el.tabIndex >= 0 &&
      (el.className === className || !el.matches('.danger, .remove')) &&
      !(coarse && el.matches('textarea, input:not([type="checkbox"], [type="radio"])')),
  );
}

/**
 * The same control in the next row, else the one before it, else whatever took its place. Outside a
 * list that is never a button that does something: after "Try again" or "Save" it is another matter.
 */
function neighbour({ trail, className, list }) {
  for (const { parent, beside } of trail) {
    if (!parent.isConnected) continue;
    if (parent.matches(`${SCREEN}, ${DIALOG}`)) return null;
    for (const box of [...beside, parent]) {
      const controls = box?.isConnected ? controlsIn(box, className).filter((el) => list || !el.matches('button.btn, [type="checkbox"]')) : [];
      if (controls.length > 0) return controls.find((el) => el.className === className) || controls[0];
    }
  }
  return null;
}

function twin(key, root) {
  return [...root.querySelectorAll(CONTROLS)].find((el) => usable(el) && keyOf(el) === key) || null;
}

/** The last place that is not in a dialog that has closed. */
const lastOpen = (seen) => seen.findLast((place) => !place.dialog || visible(place.dialog));

/** Where the focus belongs now, or null while its control only waits for an answer. */
function nextPlace(seen, root) {
  const lost = lastOpen(seen);
  if (lost?.dialog) {
    if (visible(lost.el)) return usable(lost.el) ? lost.el : null;
    // Beside a row that went, but never on what a dialog asks next.
    return (lost.list?.isConnected && neighbour(lost)) || lost.dialog;
  }
  const outside = seen.filter((place) => !place.dialog).reverse();
  const from = outside[0];
  if (from && usable(from.el)) return from.el;
  if (from && visible(from.el)) return null;
  const screen = root.querySelector('.split-right > .scroll-container') || root.querySelector('main');
  // On another page a button of the same name or place has nothing to do with it, and may change something.
  const isHere = (place) => place.hash === window.location.hash;
  // The link that was followed from this screen, or the one beside it when that is gone.
  const cameBy = () =>
    outside
      .filter((place) => isHere(place) && place.el.matches('a') && !place.el.closest('.nav'))
      .flatMap((place) => [place.key, ...place.near])
      .map((key) => screen && twin(key, screen))
      .find(Boolean);
  const same = () => from && (isHere(from) || from.el.matches('a')) && twin(from.key, root);
  return (from && isHere(from) && (same() || neighbour(from))) || cameBy() || same() || screen;
}

/** Keeps the focus off the page's body inside `root`. `skip()` is true where a screen does so itself, apart from its dialogs. */
export function keepFocus(root, skip = () => false) {
  let seen = [];
  let timer = 0;
  // A screen that took the focus itself, and its address. It holds it for what comes next.
  let resting = null;
  const isLost = () =>
    document.activeElement === document.body ||
    (document.activeElement === resting?.screen && window.location.hash !== resting.hash);

  function check() {
    timer = 0;
    const last = seen.at(-1);
    if (!isLost() || !last || (skip() && !lastOpen(seen)?.dialog)) return;
    // A press beside everything lets go of the focus on purpose.
    if (usable(last.el) && !last.waited) {
      seen = [];
      return;
    }
    const place = nextPlace(seen, root);
    if (!place) {
      last.waited = true; // for an answer
      return;
    }
    if (!place.matches(CONTROLS) && !place.hasAttribute('tabindex')) place.tabIndex = -1;
    resting = place.matches(SCREEN) ? { screen: place, hash: window.location.hash } : null;
    place.focus({ preventScroll: true });
  }
  const look = () => {
    if (!timer && seen.length > 0 && isLost()) timer = window.setTimeout(check, WAIT_MS);
  };
  const onFocus = (e) => {
    // The wait belongs to the last loss. What was lost after this gets its own.
    window.clearTimeout(timer);
    timer = 0;
    if (root.contains(e.target) && !e.target.matches(SCREEN)) seen = [...seen.filter((place) => place.el !== e.target), describe(e.target)].slice(-KEPT);
  };

  const observer = new MutationObserver(look);
  observer.observe(root, { childList: true, subtree: true, attributes: true, attributeFilter: ['disabled', 'class'] });
  const onBlur = () => window.setTimeout(look);
  document.addEventListener('focusin', onFocus);
  document.addEventListener('focusout', onBlur);
  return () => {
    observer.disconnect();
    window.clearTimeout(timer);
    document.removeEventListener('focusin', onFocus);
    document.removeEventListener('focusout', onBlur);
  };
}
