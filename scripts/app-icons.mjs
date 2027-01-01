// Draws every raster icon of the desktop apps and of the page from the mark in
// apps/ui/icons/legion.svg, so that no system shows an older one.
//
//   node scripts/app-icons.mjs
//
// Needs rsvg-convert (Debian: librsvg2-bin). Run it after the mark changes and commit the result.
// The Android and iOS icons are not drawn here.

import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const pageIcons = path.join(root, 'apps/ui/icons');
const appIcons = path.join(root, 'apps/legion-app/src-tauri/icons');

const mark = readFileSync(path.join(pageIcons, 'legion.svg'), 'utf8');
const ground = mark.match(/<rect [^>]*fill="(#[0-9a-f]{6})"/)?.[1];
const shapes = mark.match(/<rect [^>]*\/>\s*([\s\S]*)<\/svg>/)?.[1];
if (!ground || !shapes) throw new Error('legion.svg no longer starts with a filled rect');

// The same mark for the sizes of a title bar or a file list, where the real one turns to mist: it
// fills more of the tile and its edges sit on the pixels of a 16 px grid.
const ink = shapes.match(/stroke="(#[0-9a-f]{6})"/)[1];
const live = shapes.match(/<circle [^>]*fill="(#[0-9a-f]{6})"\/>\s*$/)[1];
const smallShapes = `<path d="M5 5V11H11" fill="none" stroke="${ink}" stroke-width="2"/>
  <circle cx="5" cy="5" r="2.5" fill="${ink}"/><circle cx="5" cy="11" r="2.5" fill="${ink}"/>
  <circle cx="11.5" cy="11" r="3.4" fill="${ground}"/><circle cx="11.5" cy="11" r="2.5" fill="${live}"/>`;

// The gap around the live dot is painted in the ground's colour; on a shaded tile it has to be a cut.
const gap = shapes.match(new RegExp(`<circle [^>]*fill="${ground}"/>`))[0];
const cutShapes = `<mask id="m" maskUnits="userSpaceOnUse" x="0" y="0" width="64" height="64"><rect width="64" height="64" fill="#fff"/>${gap.replace(ground, '#000')}</mask>
  ${shapes.replace(gap, '').replace('<path ', '<path mask="url(#m)" ')}`;

const svg = (size, body) =>
  `<svg xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 ${size} ${size}">${body}</svg>`;

/** The mark on its rounded tile, `inset` pixels from the edge on each side. */
function tile(size, inset = 0) {
  const side = size - 2 * inset;
  const body =
    side <= 24
      ? `<g transform="translate(${inset} ${inset}) scale(${side / 16})"><rect width="16" height="16" rx="3.6" fill="${ground}"/>${smallShapes}</g>`
      : `<g transform="translate(${inset} ${inset}) scale(${side / 64})"><rect width="64" height="64" rx="15" fill="${ground}"/>${shapes}</g>`;
  return svg(size, body);
}

/** The mark on a full square for a system that cuts the shape itself. `scale` keeps it clear of the cut. */
function square(size, scale) {
  const side = size * scale;
  const inset = (size - side) / 2;
  return svg(
    size,
    `<rect width="${size}" height="${size}" fill="${ground}"/><g transform="translate(${inset} ${inset}) scale(${side / 64})">${shapes}</g>`,
  );
}

/**
 * The mark as macOS draws app icons: an 824 px tile on a 1024 px canvas with a soft shadow, and a
 * fine light edge so that the dark tile does not sink into a dark Dock.
 */
function mac(size) {
  if (size <= 32) return tile(size, size / 16);
  const u = size / 1024;
  return svg(
    size,
    `<defs>
      <linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#2a2d31"/><stop offset="1" stop-color="#191a1d"/></linearGradient>
      <linearGradient id="e" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity=".2"/><stop offset="1" stop-color="#fff" stop-opacity=".06"/></linearGradient>
      <filter id="s" x="-20%" y="-20%" width="140%" height="140%"><feGaussianBlur stdDeviation="12"/></filter>
    </defs>
    <g transform="scale(${u})">
      <rect x="100" y="112" width="824" height="824" rx="186" fill="#000" opacity=".32" filter="url(#s)"/>
      <rect x="100" y="100" width="824" height="824" rx="186" fill="url(#g)"/>
      <rect x="103" y="103" width="818" height="818" rx="183" fill="none" stroke="url(#e)" stroke-width="6"/>
      <g transform="translate(100 100) scale(${824 / 64})">${cutShapes}</g>
    </g>`,
  );
}

const png = (source) =>
  execFileSync('rsvg-convert', ['--format=png'], { input: source, maxBuffer: 1 << 26 });

/** An .ico of PNG images. The 32 px one comes first: Tauri takes the first for the window. */
function ico(images) {
  const head = Buffer.alloc(6 + 16 * images.length);
  head.writeUInt16LE(1, 2);
  head.writeUInt16LE(images.length, 4);
  let at = head.length;
  images.forEach(([size, data], i) => {
    const entry = 6 + 16 * i;
    head.writeUInt8(size % 256, entry);
    head.writeUInt8(size % 256, entry + 1);
    head.writeUInt16LE(1, entry + 4);
    head.writeUInt16LE(32, entry + 6);
    head.writeUInt32LE(data.length, entry + 8);
    head.writeUInt32LE(at, entry + 12);
    at += data.length;
  });
  return Buffer.concat([head, ...images.map(([, data]) => data)]);
}

function icns(images) {
  const parts = images.map(([type, data]) => {
    const head = Buffer.alloc(8);
    head.write(type, 'latin1');
    head.writeUInt32BE(data.length + 8, 4);
    return Buffer.concat([head, data]);
  });
  const head = Buffer.alloc(8);
  head.write('icns', 'latin1');
  head.writeUInt32BE(8 + parts.reduce((sum, part) => sum + part.length, 0), 4);
  return Buffer.concat([head, ...parts]);
}

const put = (dir, name, data) => writeFileSync(path.join(dir, name), data);

// The page: a home screen cuts its own shape out of the maskable and the Apple ones.
put(pageIcons, 'icon-192.png', png(tile(192)));
put(pageIcons, 'icon-512.png', png(tile(512)));
put(pageIcons, 'icon-maskable-512.png', png(square(512, 0.86)));
put(pageIcons, 'apple-touch-icon.png', png(square(180, 1)));

// Linux launchers and the window icon.
for (const [name, size, inset] of [
  ['32x32.png', 32, 1],
  ['64x64.png', 64, 2],
  ['128x128.png', 128, 4],
  ['128x128@2x.png', 256, 8],
  ['icon.png', 512, 16],
]) {
  put(appIcons, name, png(tile(size, inset)));
}

put(appIcons, 'icon.ico', ico([32, 16, 20, 24, 40, 48, 64, 256].map((size) => [size, png(tile(size))])));
for (const size of [30, 44, 71, 89, 107, 142, 150, 284, 310]) {
  put(appIcons, `Square${size}x${size}Logo.png`, png(tile(size)));
}
put(appIcons, 'StoreLogo.png', png(tile(50)));

const macSizes = {
  icp4: 16, icp5: 32, ic07: 128, ic08: 256, ic09: 512, // points
  ic11: 32, ic12: 64, ic13: 256, ic14: 512, ic10: 1024, // the same at two pixels a point
};
put(appIcons, 'icon.icns', icns(Object.entries(macSizes).map(([type, size]) => [type, png(mac(size))])));
