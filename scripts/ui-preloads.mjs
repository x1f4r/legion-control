#!/usr/bin/env node
// Keeps the list of modules in apps/ui/index.html that the browser fetches at once, before it has
// read the imports that lead to them: every module app.js reaches through static imports.
//
//   node scripts/ui-preloads.mjs            fail if the list is out of date
//   node scripts/ui-preloads.mjs --write    write it

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const UI_ROOT = fileURLToPath(new URL('../apps/ui/', import.meta.url));
const STATIC_IMPORT = /^(?:import|export)\s(?:[^'";]*?\sfrom\s*)?['"](\.[^'"]+)['"]/gm;
const LINKS = /(?:^ *<link rel="modulepreload" [^>]*>\r?\n)*(?=<\/head>)/m;

/** The modules `/app.js` needs before it can run, nearest first. */
export function startModules(root = UI_ROOT) {
  const found = ['/app.js'];
  for (const module of found) {
    const source = fs.readFileSync(path.join(root, module), 'utf8');
    for (const [, target] of source.matchAll(STATIC_IMPORT)) {
      const next = path.posix.join(path.posix.dirname(module), target);
      if (!found.includes(next)) found.push(next);
    }
  }
  return found.slice(1);
}

/** `page` with one link for each of `modules` at the end of its head. */
export function withPreloads(page, modules) {
  // A checkout on Windows may have its own line ends.
  const end = page.includes('\r\n') ? '\r\n' : '\n';
  const links = modules.map((href) => `  <link rel="modulepreload" href="${href}">${end}`).join('');
  return page.replace(LINKS, () => links);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const file = path.join(UI_ROOT, 'index.html');
  const page = fs.readFileSync(file, 'utf8');
  const next = withPreloads(page, startModules());
  if (process.argv.includes('--write')) {
    fs.writeFileSync(file, next);
  } else if (next !== page) {
    console.error('apps/ui/index.html does not list the modules app.js imports now. Run:');
    console.error('  node scripts/ui-preloads.mjs --write');
    process.exitCode = 1;
  }
}
