// Search in files: which files on which machine contain some words.

import { html, useEffect, useRef, useState } from '../../vendor/preact-htm.js';
import { escapeRegExp, groupMatches, readFrom, SEARCH_MS, splitHits, trimLine } from '../../lib/manage.js';
import { parentFilePath } from '../../lib/files.js';
import { routeHref } from '../../lib/route.js';
import { LONG_LINE, shortName } from '../../lib/format.js';
import { Empty } from '../common.js';
import { FileNameSingle } from '../file-name.js';
import { Gaps, MachineSelect } from './parts.js';

const MATCHES = 200;
const LINES = 3;

// Kept while the app is open, so coming back from a file finds the results again.
// `left` are the machines that were still to answer, and the page's history entry has the same `id`.
let last = { id: 0, text: '', folder: '~', machine: '', results: null, left: [] };

export function TextSearchScreen({ item = null, capsStore, snapshot, onRegisterRefresh, onRefreshFleet }) {
  // Opened for one machine, it must not show what others answered. Coming back to a search is not
  // opening it: the person may have chosen another machine there.
  useState(() => {
    if (item && window.history.state?.textSearch !== last.id) last = { ...last, machine: item, results: null, left: [] };
  });
  const machines = snapshot?.machines || [];
  const on = machines.filter((m) => m.reachable);
  // One that has not said yet whether it is on is asked too, or it would be left out without a word.
  const names = machines.filter((m) => m.reachable || m.asking).map((m) => m.name);
  const [text, setText] = useState(last.text);
  const [folder, setFolder] = useState(last.folder);
  const [machine, setMachine] = useState(last.machine);
  const [results, setResults] = useState(last.results);
  const [busy, setBusy] = useState(false);
  const stop = useRef(null);
  const asked = useRef([]);
  // Leaving stops the search.
  useEffect(() => () => stop.current?.abort(), []);
  useEffect(() => {
    // Who had not answered when the person left, and who came on since the search.
    if (!results) return;
    const due = results.machine ? [] : names.filter((name) => !results.reads.has(name));
    const wanted = [...new Set([...last.left, ...due])];
    if (wanted.some((name) => !asked.current.includes(name))) ask(results, wanted);
  }, [names.join('\n')]);
  useEffect(() => {
    last = { ...last, text, folder, machine, results };
  }, [text, folder, machine, results]);

  function search() {
    const needle = text.trim();
    if (!needle) return undefined;
    last.id = Date.now();
    window.history.replaceState({ ...window.history.state, textSearch: last.id }, '');
    return ask({ needle, where: folder.trim() || '~', machine, reads: new Map() }, machine ? [machine] : names);
  }

  /** The search on the screen again. What was found stays until each machine has answered anew. */
  const again = useRef(null);
  again.current = () => {
    if (!results) return undefined;
    if (machines.some((m) => !m.reachable)) onRefreshFleet?.({ background: true, forceOffline: true });
    const whom = results.machine ? [results.machine] : names;
    return ask({ ...results, reads: new Map([...results.reads].filter(([name]) => whom.includes(name))) }, whom);
  };
  useEffect(() => onRegisterRefresh?.(() => again.current()), [onRegisterRefresh]);

  /** Stops what is being asked, so `names` has everyone whose answer is still wanted. */
  async function ask(from, whom) {
    const { needle, where } = from;
    asked.current = whom;
    stop.current?.abort();
    const abort = new AbortController();
    stop.current = abort;
    setBusy(true);
    setResults(from);
    last.left = whom;
    await Promise.all(
      whom.map(async (name) => {
        let read;
        try {
          const args = { path: where, pattern: escapeRegExp(needle), ignore_case: true, limit: MATCHES };
          const { value } = await readFrom(capsStore, name, 'fs.grep', args, { signal: abort.signal, ms: SEARCH_MS });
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

  const reads = results?.reads || new Map();
  const groups = [...reads]
    .map(([name, read]) => ({ name, files: groupMatches(read.value), truncated: read.value?.truncated }))
    .filter((g) => g.files.length > 0);
  const count = groups.reduce((sum, g) => sum + g.files.length, 0);
  return html`
    <div class="manage">
      <form role="search" class="manage-search" onSubmit=${(e) => {
        e.preventDefault();
        // Puts the keyboard of a phone away.
        if (window.matchMedia('(pointer: coarse)').matches) document.activeElement?.blur?.();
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
            <h2 class="label label-row">
              <span>${shortName(name)}</span>
              <span class="label-fact">${truncated ? 'The first ' : ''}${files.length === 1 ? (truncated ? 'file' : '1 file') : `${files.length} files`}</span>
            </h2>
            <div class="list">
              ${files.map(({ path, matches }, at) => {
                const parent = parentFilePath(path) || '~';
                return html`
                  <a key=${path} class="row manage-match"
                    href=${routeHref({ section: 'files', view: 'folder', machine: name, path: parent, viewer: { machine: name, path } })}>
                    <span class="body">
                      <${FileNameSingle} className="title fn-title" name=${path.split(/[\\/]/).pop()} lines=${2} />
                      <span class="sub"><bdi title=${parent}>${shortName(parent, LONG_LINE)}</bdi></span>
                      <span class="manage-lines mono">
                        ${matches.slice(0, LINES).map(
                          (m) => html`<span key=${m.line}><i>${m.line}</i><span>${splitHits(trimLine(m.text, results.needle), results.needle).map(
                            (part, i) => (part.hit ? html`<mark key=${i}>${part.text}</mark>` : part.text),
                          )}</span></span>`,
                        )}
                      </span>
                      ${matches.length > LINES
                        ? html`<span class="sub">${truncated && at === files.length - 1 ? 'At least ' : ''}${matches.length - LINES} more in this file</span>`
                        : null}
                    </span>
                  </a>
                `;
              })}
            </div>
          </section>
        `,
      )}
      <p class=${busy ? 'manage-gaps' : 'sr-only'} role="status">${busy ? 'Searching…' : count ? `${count}${groups.some((g) => g.truncated) ? ' or more' : ''} found` : null}</p>
      ${results && !busy && groups.length === 0 && [...reads.values()].some((r) => r.value)
        ? html`<${Empty}>Nothing found. Hidden files and files that Git ignores were not searched.<//>`
        : null}
      ${!results ? html`<${Empty} icon="search">Looks inside text files, not at their names.<//>` : null}
      ${results ? html`<${Gaps} machines=${results.machine ? machines.filter((m) => m.name === results.machine) : machines} reads=${reads}
            onRetry=${(names) => ask(results, [...new Set([...last.left, ...names])])} />` : null}
    </div>
  `;
}
