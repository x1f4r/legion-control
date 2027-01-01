// Search in files: which files on which machine contain some words.

import { html, useEffect, useRef, useState } from '../../vendor/preact-htm.js';
import { escapeRegExp, groupMatches, splitHits, trimLine } from '../../lib/manage.js';
import { parentFilePath } from '../../lib/files.js';
import { routeHref } from '../../lib/route.js';
import { Icon } from '../../icons.js';
import { Gaps, MachineSelect } from './parts.js';

const MATCHES = 200;
const LINES = 3;

// Kept while the app is open, so coming back from a file finds the results again.
// `left` are the machines that were still to answer, and the page's history entry has the same `id`.
let last = { id: 0, text: '', folder: '~', machine: '', results: null, left: [] };

export function TextSearchScreen({ item = null, capsStore, snapshot, onRegisterRefresh }) {
  // Opened for one machine, it must not show what others answered. Coming back to a search is not
  // opening it: the person may have chosen another machine there.
  useState(() => {
    if (item && window.history.state?.textSearch !== last.id) last = { ...last, machine: item, results: null, left: [] };
  });
  const machines = snapshot?.machines || [];
  const on = machines.filter((m) => m.reachable);
  const [text, setText] = useState(last.text);
  const [folder, setFolder] = useState(last.folder);
  const [machine, setMachine] = useState(last.machine);
  const [results, setResults] = useState(last.results);
  const [busy, setBusy] = useState(false);
  const stop = useRef(null);
  useEffect(() => {
    // Leaving stops the search. The machines that had not answered are asked when coming back.
    if (last.results && last.left.length) ask(last.results, last.left);
    return () => stop.current?.abort();
  }, []);
  useEffect(() => {
    last = { ...last, text, folder, machine, results };
  }, [text, folder, machine, results]);

  function search() {
    const needle = text.trim();
    if (!needle) return undefined;
    last.id = Date.now();
    window.history.replaceState({ ...window.history.state, textSearch: last.id }, '');
    // One that has not said yet whether it is on is asked too, or it would be left out without a word.
    const names = machine ? [machine] : machines.filter((m) => m.reachable || m.asking).map((m) => m.name);
    return ask({ needle, where: folder.trim() || '~', machine, reads: new Map() }, names);
  }

  /** Stops what is being asked, so `names` has everyone whose answer is still wanted. */
  async function ask(from, names) {
    const { needle, where } = from;
    stop.current?.abort();
    const abort = new AbortController();
    stop.current = abort;
    setBusy(true);
    setResults(from);
    last.left = names;
    await Promise.all(
      names.map(async (name) => {
        let read;
        try {
          const { value } = await capsStore.call(
            'fs.grep',
            { path: where, pattern: escapeRegExp(needle), ignore_case: true, limit: MATCHES },
            { on: name, signal: abort.signal },
          );
          read = { value };
        } catch (error) {
          read = { error };
        }
        if (abort.signal.aborted) return;
        last.left = last.left.filter((each) => each !== name);
        setResults((prev) => ({ ...from, reads: new Map(prev?.reads).set(name, read) }));
      }),
    );
    if (!abort.signal.aborted) setBusy(false);
  }
  useEffect(() => onRegisterRefresh?.(search), [onRegisterRefresh, text, folder, machine]);

  const reads = results?.reads || new Map();
  const groups = [...reads]
    .map(([name, read]) => ({ name, files: groupMatches(read.value), truncated: read.value?.truncated }))
    .filter((g) => g.files.length > 0);
  return html`
    <div class="manage">
      <form role="search" class="manage-search" onSubmit=${(e) => {
        e.preventDefault();
        document.activeElement?.blur?.();
        search();
      }}>
        <div class="manage-filter">
          <input class="input plain" type="search" aria-label="Words to look for" placeholder="Words in a file" value=${text}
            enterkeyhint="search" autocapitalize="off" autocomplete="off" spellcheck=${false} onInput=${(e) => setText(e.currentTarget.value)} />
          <button type="submit" class="btn primary" disabled=${!text.trim()}>Search</button>
        </div>
        <div class="manage-filter">
          <${MachineSelect} names=${on.map((m) => m.name)} value=${machine} every=${true} onChange=${setMachine} />
          <input class="input" aria-label="Folder" value=${folder} autocapitalize="off" autocomplete="off" spellcheck=${false}
            onInput=${(e) => setFolder(e.currentTarget.value)} />
        </div>
      </form>
      ${groups.map(
        ({ name, files, truncated }) => html`
          <section key=${name}>
            <p class="label label-row">
              <span>${name}</span>
              <span class="label-fact">${truncated ? `The first ${files.length} files` : files.length === 1 ? '1 file' : `${files.length} files`}</span>
            </p>
            <div class="list">
              ${files.map(({ path, matches }) => {
                const parent = parentFilePath(path) || '~';
                return html`
                  <a key=${path} class="row manage-match"
                    href=${routeHref({ section: 'files', view: 'folder', machine: name, path: parent, viewer: { machine: name, path } })}>
                    <span class="body">
                      <span class="title"><bdi>${path.split(/[\\/]/).pop()}</bdi></span>
                      <span class="sub"><bdi>${parent}</bdi></span>
                      <span class="manage-lines mono">
                        ${matches.slice(0, LINES).map(
                          (m) => html`<span key=${m.line}><i>${m.line}</i><span>${splitHits(trimLine(m.text, results.needle), results.needle).map(
                            (part, i) => (part.hit ? html`<mark key=${i}>${part.text}</mark>` : part.text),
                          )}</span></span>`,
                        )}
                      </span>
                      ${matches.length > LINES ? html`<span class="sub">${matches.length - LINES} more in this file</span>` : null}
                    </span>
                  </a>
                `;
              })}
            </div>
          </section>
        `,
      )}
      ${busy ? html`<p class="manage-gaps" role="status">Searching…</p>` : null}
      ${results && !busy && groups.length === 0 && [...reads.values()].some((r) => r.value)
        ? html`<div class="empty">No file there says “${results.needle}”.</div>`
        : null}
      ${!results ? html`<div class="empty manage-empty"><${Icon} name="search" />Looks inside text files, not at their names.</div>` : null}
      ${results ? html`<${Gaps} machines=${results.machine ? machines.filter((m) => m.name === results.machine) : machines} reads=${reads}
            onRetry=${(names) => ask(results, [...new Set([...last.left, ...names])])} />` : null}
    </div>
  `;
}
