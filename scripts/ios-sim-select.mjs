// Pick the simulators CI tries the app on: of the newest iOS that has both, a plain iPhone and a
// full-size iPad.
//
//   node scripts/ios-sim-select.mjs <output of "simctl list devices available --json"> iphone|ipad ...
//
// Prints a line for each kind asked for: the kind, the device's id and its name without spaces.
import fs from 'node:fs';
import { pathToFileURL } from 'node:url';

const version = runtime => runtime.match(/\d+/g).map(Number);
const newestFirst = (a, b) => {
  const [left, right] = [version(a), version(b)];
  const at = left.findIndex((part, index) => part !== right[index]);
  return at < 0 ? right.length - left.length : (right[at] ?? -1) - left[at];
};
const PREFERRED = {
  iphone: name => !/\b(Pro|Air|Plus|SE)\b|e$/.test(name),
  ipad: name => /\b(Air|Pro)\b/.test(name),
};

export function select(listed, kinds) {
  for (const runtime of Object.keys(listed.devices).filter(name => name.includes('SimRuntime.iOS-')).sort(newestFirst)) {
    const of = kind => listed.devices[runtime]
      .filter(({ name, isAvailable }) => isAvailable && name.toLowerCase().startsWith(kind))
      .sort((a, b) => PREFERRED[kind](b.name) - PREFERRED[kind](a.name) || (a.name < b.name ? -1 : 1));
    if (of('iphone').length && of('ipad').length) return kinds.map(kind => ({ kind, ...of(kind)[0] }));
  }
  throw new Error('No iOS simulator runtime has both an iPhone and an iPad');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [file, ...kinds] = process.argv.slice(2);
  for (const { kind, udid, name } of select(JSON.parse(fs.readFileSync(file, 'utf8')), kinds)) {
    console.log(kind, udid, name.replaceAll(' ', '_'));
  }
}
