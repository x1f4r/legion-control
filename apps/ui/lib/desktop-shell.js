// What the page and the window around it tell each other on macOS, Windows and Linux: the theme for
// the frame, the menu bar and its shortcuts, files dragged over the window, and news of jobs that
// end while the person is elsewhere.

import { friendlyJobName } from './activity.js';

/** Commands that only go to a place in the interface. */
const PLACES = {
  machines: '#/machines',
  files: '#/files',
  activity: '#/activity',
  settings: '#/settings',
  updates: '#/settings/about',
  pair: '#/settings/connections/pair',
};

const ZOOM = { 'zoom-in': 1, 'zoom-out': -1, 'zoom-reset': 0 };

const NUMBERED = ['machines', 'files', 'activity'];

/**
 * The command a key press stands for where there is no menu bar to answer it, or null. Jump to is
 * not here: the interface answers Ctrl K itself, in a browser too.
 */
export function shortcutCommand(event, { mac = false } = {}) {
  if (mac || !event || event.defaultPrevented || event.isComposing) return null;
  const key = String(event.key || '');
  if (key === 'F11' && !event.ctrlKey && !event.altKey && !event.shiftKey && !event.metaKey) {
    return event.repeat ? null : 'fullscreen';
  }
  if (!event.ctrlKey || event.altKey || event.metaKey) return null;
  // A plus is a shifted key on many keyboards, and its own key on others.
  if (key === '+' || key === '=') return 'zoom-in';
  if (event.shiftKey) return null;
  if (key === '-') return 'zoom-out';
  if (event.repeat) return null;
  if (key === '0') return 'zoom-reset';
  if (key === ',') return 'settings';
  const lower = key.toLowerCase();
  if (lower === 'w' || lower === 'q') return 'close';
  return NUMBERED[Number(key) - 1] || null;
}

/** The theme as the frame needs it: what was picked, and how that comes out now. */
export function frameTheme(picked, prefersLight) {
  const theme = picked === 'light' || picked === 'dark' ? picked : 'system';
  return { theme, dark: theme === 'system' ? !prefersLight : theme === 'dark' };
}

/** Jobs a tool's answer says it left running: `[{ id, machine, name }]`. */
export function startedJobs(tool, args, result, on) {
  if (!result || typeof result !== 'object') return [];
  if (tool === 'job.start' && result.id) {
    const command = args?.cmd || args?.argv?.join(' ');
    return [{ id: result.id, machine: on, name: args?.name || friendlyJobName({ name: result.name, command }) }];
  }
  return [];
}

const ENDED = new Set(['succeeded', 'failed', 'cancelled', 'interrupted']);

/** What to say about a job that ended, or null when there is no news in it. */
export function jobNews(job, status) {
  const { name } = job;
  const on = job.machine ? ` on ${job.machine}` : '';
  if (status?.state === 'succeeded') return { title: `Finished${on}`, body: name };
  if (status?.state === 'failed') return { title: `Failed${on}`, body: name };
  if (status?.state === 'interrupted') return { title: `Interrupted${on}`, body: name };
  return null;
}

/**
 * Follows jobs this app started until they end. `status(job)` asks the machine and `notify(news)`
 * posts. A machine that stays silent is given up after a while, since its job list tells the rest.
 */
export function createJobWatch({ status, notify, every = 10000, patience = 30, wait = defaultWait }) {
  const following = new Set();
  return async function follow(job) {
    const key = `${job.machine || ''}/${job.id}`;
    if (following.has(key)) return;
    following.add(key);
    try {
      let misses = 0;
      while (misses < patience) {
        await wait(every);
        let now = null;
        try {
          now = await status(job);
          misses = 0;
        } catch {
          misses += 1;
          continue;
        }
        if (!ENDED.has(now?.state)) continue;
        const news = jobNews(job, now);
        if (news) await notify(news);
        return;
      }
    } catch {
      // News that cannot be posted is only missed.
    } finally {
      following.delete(key);
    }
  };
}

function defaultWait(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Connects the page to its window. Called once, by the app link on a desktop system. */
export function connectDesktopShell({ invoke, listen, win = window }) {
  const doc = win.document;
  const root = doc?.documentElement;
  if (!root || typeof win.MutationObserver !== 'function') return;
  const mac = String(win.navigator?.platform || '').startsWith('Mac');
  const quietly = (command, args) => Promise.resolve(invoke(command, args)).catch(() => {});

  const light = win.matchMedia?.('(prefers-color-scheme: light)');
  let told = '';
  const tellTheme = () => {
    const next = frameTheme(root.dataset.theme, Boolean(light?.matches));
    const key = `${next.theme} ${next.dark}`;
    if (key === told) return;
    told = key;
    quietly('window_set_theme', next);
  };
  new win.MutationObserver(tellTheme).observe(root, { attributes: true, attributeFilter: ['data-theme'] });
  light?.addEventListener?.('change', tellTheme);

  const run = (command) => {
    if (command in ZOOM) {
      quietly('window_zoom', { step: ZOOM[command] });
    } else if (command === 'close' || command === 'fullscreen') {
      quietly('window_action', { action: command });
    } else if (command === 'jump') {
      // Jump to knows when it may open, so the menu presses its key.
      doc.body.dispatchEvent(
        new win.KeyboardEvent('keydown', { key: 'k', metaKey: mac, ctrlKey: !mac, bubbles: true, cancelable: true }),
      );
    } else if (PLACES[command] && !doc.querySelector('[aria-modal="true"]')) {
      win.location.hash = PLACES[command];
    }
  };

  win.addEventListener('keydown', (event) => {
    const command = shortcutCommand(event, { mac });
    if (!command) return;
    event.preventDefault();
    run(command);
  });

  const heard = (name, handler) => Promise.resolve(listen(name, (event) => handler(event?.payload))).catch(() => {});
  heard('legion://menu', (id) => run(String(id || '')));
  heard('legion://files-over', (over) => {
    if (over) root.dataset.filesOver = 'true';
    else delete root.dataset.filesOver;
  });
  tellTheme();
}
