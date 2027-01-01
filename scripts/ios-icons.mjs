// Draws the iOS app icon from the mark in apps/ui/icons/legion.svg: the usual one, the one iOS
// puts on its own dark tile, and the grey one it tints.
//
//   node scripts/ios-icons.mjs
//
// Needs rsvg-convert (Debian: librsvg2-bin) and ImageMagick. Run it after the mark changes and
// commit the result. Xcode makes the smaller sizes itself. The Android icons are vector drawables
// in gen/android/app/src/main/res.

import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const out = path.join(root, 'apps/legion-app/src-tauri/gen/apple/Assets.xcassets/AppIcon.appiconset');
const SIZE = 1024;

const mark = readFileSync(path.join(root, 'apps/ui/icons/legion.svg'), 'utf8');
const ground = mark.match(/<rect [^>]*fill="(#[0-9a-f]{6})"/)?.[1];
const shapes = mark.match(/<rect [^>]*\/>\s*([\s\S]*)<\/svg>/)?.[1];
const ink = shapes?.match(/stroke="(#[0-9a-f]{6})"/)?.[1];
const live = shapes?.match(/<circle [^>]*fill="(#[0-9a-f]{6})"\/>\s*$/)?.[1];
if (!ground || !ink || !live) throw new Error('legion.svg is no longer a filled rect with the mark on it');

const svg = (body) =>
  `<svg xmlns="http://www.w3.org/2000/svg" width="${SIZE}" height="${SIZE}" viewBox="0 0 64 64">${body}</svg>`;
const on = (colour, body) => svg(`<rect width="64" height="64" fill="${colour}"/>${body}`);

// The gap around the live dot is painted in the ground's colour; on iOS's tile it has to be a cut.
const gap = shapes.match(new RegExp(`<circle [^>]*fill="${ground}"/>`))[0];
const cut = `<mask id="m" maskUnits="userSpaceOnUse" x="0" y="0" width="64" height="64"><rect width="64" height="64" fill="#fff"/>${gap.replace(ground, '#000')}</mask>
  ${shapes.replace(gap, '').replace('<path ', '<path mask="url(#m)" ')}`;

const grey = shapes.replaceAll(ground, '#000000').replaceAll(ink, '#ffffff').replaceAll(live, '#a6a6a6');

function png(name, source, { opaque }) {
  const drawn = execFileSync('rsvg-convert', ['--format=png'], { input: source, maxBuffer: 1 << 26 });
  // The App Store refuses an icon with an alpha channel, even an unused one.
  const data = opaque
    ? execFileSync('magick', ['png:-', '-alpha', 'off', '-strip', 'png24:-'], { input: drawn, maxBuffer: 1 << 26 })
    : drawn;
  writeFileSync(path.join(out, name), data);
}

png('AppIcon.png', on(ground, shapes), { opaque: true });
png('AppIcon-dark.png', svg(cut), { opaque: false });
png('AppIcon-tinted.png', on('#000000', grey), { opaque: true });

const image = (filename, look) => ({
  ...(look ? { appearances: [{ appearance: 'luminosity', value: look }] } : {}),
  filename,
  idiom: 'universal',
  platform: 'ios',
  size: `${SIZE}x${SIZE}`,
});
writeFileSync(
  path.join(out, 'Contents.json'),
  `${JSON.stringify(
    {
      images: [image('AppIcon.png'), image('AppIcon-dark.png', 'dark'), image('AppIcon-tinted.png', 'tinted')],
      info: { author: 'xcode', version: 1 },
    },
    null,
    2,
  )}\n`,
);
