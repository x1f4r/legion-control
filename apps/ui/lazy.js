// The large views the Machines screen does not need, each loaded when it is first shown or as soon
// as the first screen is up and the browser has nothing else to do.

import { html, useEffect, useState } from './vendor/preact-htm.js';

const SAY_LOADING_AFTER_MS = 400;

/** A component that stands for `name` in the module `load` imports. `quiet` says nothing meanwhile. */
export function lazy(load, name, { quiet = false } = {}) {
  let View = null;
  let loading = null;

  function start() {
    loading ??= load().then(
      (module) => {
        View = module[name];
      },
      (err) => {
        loading = null;
        throw err;
      },
    );
    return loading;
  }

  function Lazy(props) {
    const [phase, setPhase] = useState('waiting');
    const drawn = Boolean(View);
    useEffect(() => {
      if (drawn) return undefined;
      let alive = true;
      const move = (next) => {
        window.clearTimeout(timer);
        if (alive) setPhase(next);
      };
      // Also when the module came after the first drawing: that one is still empty.
      const timer = window.setTimeout(() => move('slow'), SAY_LOADING_AFTER_MS);
      start().then(() => move('ready'), () => move('failed'));
      return () => {
        alive = false;
        window.clearTimeout(timer);
      };
    }, []);

    if (View) return html`<${View} ...${props} />`;
    if (quiet) return null;
    if (phase === 'slow') return html`<div class="empty" role="status">Loading…</div>`;
    if (phase === 'failed') {
      // The node was updated or is out of reach. The page that loads next names the files it has.
      return html`
        <div class="empty" role="alert">
          <p>This could not be loaded.</p>
          <button type="button" class="btn" onClick=${() => window.location.reload()}>Reload</button>
        </div>
      `;
    }
    return null;
  }
  Lazy.load = start;
  return Lazy;
}

const files = () => import('./views/files.js');

export const FilesView = lazy(files, 'FilesView');
// The screen above it already says that it could not be loaded.
export const FilesDock = lazy(files, 'FilesDock', { quiet: true });
export const FilesViewer = lazy(() => import('./views/files-viewer.js'), 'FilesViewer');
export const SettingsView = lazy(() => import('./views/settings.js'), 'SettingsView');
export const ActionsView = lazy(() => import('./views/actions.js'), 'ActionsView');
export const ManageScreen = lazy(() => import('./views/manage/index.js'), 'ManageScreen');

function idle() {
  return new Promise((resolve) => {
    if (typeof window.requestIdleCallback === 'function') {
      window.requestIdleCallback(resolve, { timeout: 2000 });
    } else {
      window.setTimeout(resolve, 200);
    }
  });
}

/** Loads the rest one by one, so that opening any of them later waits for nothing. */
export async function loadOtherViews() {
  for (const view of [FilesView, FilesDock, FilesViewer, SettingsView, ActionsView, ManageScreen]) {
    await idle();
    try {
      await view.load();
    } catch {
      // Showing the view tries again and says so.
    }
  }
}
