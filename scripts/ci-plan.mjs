// Works out which of the costly CI jobs a pull request can affect, so that the others need not run.
// Main always runs every one of them, and so does a run started by hand.
//
//   node scripts/ci-plan.mjs >> "$GITHUB_OUTPUT"
//
// It reads the merge commit GitHub makes for a pull request, so the checkout has to be two commits
// deep. Each line it prints is a job's name with true or false, or with the crates it concerns.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// A change to one of these can affect any job that builds something.
const EVERYTHING = /^(Cargo\.(toml|lock)|rust-toolchain\.toml|\.cargo\/.*|crates\/[^/]+|scripts\/(ci-|retry-).*)$/;
// Nothing here is part of a crate that depends on the one it lies in.
const OWN = /^crates\/[^/]+\/(tests|benches|examples)\/|\.md$/;

/** Each crate with the workspace crates its manifest names, in any section. */
export function crateGraph(root = '.') {
  const dir = path.join(root, 'crates');
  return Object.fromEntries(fs.globSync('*/Cargo.toml', { cwd: dir }).map(path.dirname).sort().map(name => {
    const manifest = fs.readFileSync(path.join(dir, name, 'Cargo.toml'), 'utf8');
    const named = [...manifest.matchAll(/^(legion-[a-z]+)(?=\s*=|\.workspace)/gm)].map(match => match[1]);
    return [name, [...new Set(named)].filter(each => each !== name)];
  }));
}

/** The crates with everything they are built from. */
export function builtFrom(graph, crates) {
  const found = new Set();
  const visit = name => {
    if (found.has(name)) return;
    found.add(name);
    graph[name].forEach(visit);
  };
  crates.forEach(visit);
  return found;
}

/** What each job needs, given the files a pull request changes, or null for all of them. */
export function plan(changed, graph) {
  const every = !changed || changed.some(file => EVERYTHING.test(file));
  const crateOf = file => /^crates\/([^/]+)\//.exec(file)?.[1];
  // Whether a change reaches a program built from these crates.
  const built = (...crates) => {
    const inputs = builtFrom(graph, crates);
    return changed.some(file => inputs.has(crateOf(file)) && !OWN.test(file));
  };
  const under = (...places) => changed.some(file => places.some(place => file.startsWith(place)) && !file.endsWith('.md'));
  const needs = condition => every || condition();

  const manifests = changed?.filter(file => /^crates\/[^/]+\/Cargo\.toml$/.test(file)).map(crateOf) ?? [];
  const alone = Object.keys(graph).filter(name => needs(() => under(`crates/${name}/`)
    || manifests.some(each => builtFrom(graph, [name]).has(each))));

  return {
    // The script and UI unit tests on macOS and Windows. Linux always runs them.
    scripts: needs(() => changed.some(file => !/^(crates|docs|\.github)\/|\.md$/.test(file))),
    // Transfers and streams with the feature that is still off by default.
    features: needs(() => under('.github/workflows/checks.yml', 'crates/legion-net/', 'crates/legion-cli/')
      || built('legion-net', 'legion-cli')),
    // Crates to build without the rest of the workspace.
    alone: alone.join(' '),
    // The real-disk benchmark of the sync engine.
    throughput: needs(() => under('.github/workflows/checks.yml', 'crates/legion-sync/tests/perf_scale.rs') || built('legion-sync')),
    // The UI in a real browser against a real node.
    browser: needs(() => under('.github/workflows/checks.yml', 'apps/ui/') || built('legion-cli')),
  };
}

/** The files a pull request changes, or null outside of one. */
export function changedFiles(root = '.', env = process.env) {
  if (env.GITHUB_EVENT_NAME !== 'pull_request') return null;
  return execFileSync('git', ['diff', '--name-only', '--no-renames', '-z', 'HEAD^1', 'HEAD'], { cwd: root, encoding: 'utf8' })
    .split('\0').filter(Boolean);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  for (const [job, needed] of Object.entries(plan(changedFiles(), crateGraph()))) console.log(`${job}=${needed}`);
}
