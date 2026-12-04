// Small TIFF, camera raw and HEIC files for the browser tests. Raw containers wrap the JPEG
// fixture as their embedded preview, laid out the way each camera family stores it; the node's
// own tests (`crates/legion-tools/tests/support/picture_fixtures.rs`) cover orientation and
// hostile variants, so these only need to be real enough for `fs.thumb` to find a picture.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const FIXTURE_DIR = fileURLToPath(new URL('../../../crates/legion-tools/tests/fixtures/pictures/', import.meta.url));

const SHORT = 3;
const LONG = 4;
const UNDEFINED = 7;

/** Reads a picture fixture shared with the node's tests. */
export function pictureFixture(name) {
  return fs.readFileSync(path.join(FIXTURE_DIR, name));
}

/**
 * An append-only little-endian TIFF writer: blobs and IFDs land in the order written, so every
 * offset an IFD needs is known when it is written.
 */
class TiffWriter {
  constructor(magic) {
    const head = Buffer.alloc(8);
    head.write('II', 0, 'ascii');
    head.writeUInt16LE(magic, 2);
    this.parts = [head];
    this.length = 8;
  }

  /** Appends `data` on a word boundary and returns its offset. */
  blob(data) {
    if (this.length % 2 === 1) this.push(Buffer.alloc(1));
    const at = this.length;
    this.push(data);
    return at;
  }

  /** Appends SHORT values and returns their offset. */
  shorts(values) {
    const data = Buffer.alloc(values.length * 2);
    values.forEach((v, i) => data.writeUInt16LE(v, i * 2));
    return this.blob(data);
  }

  /** Appends LONG values and returns their offset. */
  longs(values) {
    const data = Buffer.alloc(values.length * 4);
    values.forEach((v, i) => data.writeUInt32LE(v, i * 4));
    return this.blob(data);
  }

  /** Appends an IFD of `[tag, type, count, value]` entries with a next-IFD offset. */
  ifd(entries, next = 0) {
    const sorted = [...entries].sort((a, b) => a[0] - b[0]);
    const data = Buffer.alloc(2 + sorted.length * 12 + 4);
    data.writeUInt16LE(sorted.length, 0);
    sorted.forEach(([tag, type, count, value], i) => {
      const at = 2 + i * 12;
      data.writeUInt16LE(tag, at);
      data.writeUInt16LE(type, at + 2);
      data.writeUInt32LE(count, at + 4);
      if (type === SHORT && count === 1) data.writeUInt16LE(value, at + 8);
      else data.writeUInt32LE(value, at + 8);
    });
    data.writeUInt32LE(next, data.length - 4);
    return this.blob(data);
  }

  push(data) {
    this.parts.push(data);
    this.length += data.length;
  }

  /** The finished file, with the header pointing at `firstIfd`. */
  finish(firstIfd) {
    const out = Buffer.concat(this.parts);
    out.writeUInt32LE(firstIfd, 4);
    return out;
  }
}

/** Raw RGB pixels of the quadrant picture: red, green, blue and white quarters. */
function quadrantPixels(width, height) {
  const quarters = [
    [224, 16, 16],
    [16, 192, 16],
    [16, 16, 224],
    [255, 255, 255],
  ];
  const out = Buffer.alloc(width * height * 3);
  for (let y = 0; y < height; y += 1) {
    for (let x = 0; x < width; x += 1) {
      const q = (y < height / 2 ? 0 : 2) + (x < width / 2 ? 0 : 1);
      out.set(quarters[q], (y * width + x) * 3);
    }
  }
  return out;
}

/** IFD fields of an uncompressed 8-bit RGB picture held in one strip. */
function rgbStripFields(w, width, height) {
  const pixels = quadrantPixels(width, height);
  const strip = w.blob(pixels);
  const bps = w.shorts([8, 8, 8]);
  return [
    [0x0100, LONG, 1, width],
    [0x0101, LONG, 1, height],
    [0x0102, SHORT, 3, bps],
    [0x0103, SHORT, 1, 1],
    [0x0106, SHORT, 1, 2],
    [0x0111, LONG, 1, strip],
    [0x0115, SHORT, 1, 3],
    [0x0116, LONG, 1, height],
    [0x0117, LONG, 1, pixels.length],
  ];
}

/** A raw sensor IFD: CFA photometric and a lossless-JPEG strip header that is not a preview. */
function cfaIfd(w) {
  const strip = Buffer.alloc(4096, 0x5a);
  Buffer.from([0xff, 0xd8, 0xff, 0xc3, 0x00, 0x0e, 14, 0x0f, 0xa0, 0x17, 0x70, 2, 1, 0x11, 0, 2, 0x11, 0]).copy(strip);
  const at = w.blob(strip);
  return w.ifd([
    [0x00fe, LONG, 1, 0],
    [0x0100, LONG, 1, 6000],
    [0x0101, LONG, 1, 4000],
    [0x0102, SHORT, 1, 14],
    [0x0103, SHORT, 1, 7],
    [0x0106, SHORT, 1, 32803],
    [0x0111, LONG, 1, at],
    [0x0115, SHORT, 1, 1],
    [0x0117, LONG, 1, strip.length],
  ]);
}

/** An uncompressed RGB TIFF of the quadrant picture. */
export function tiffPicture(width = 128, height = 96) {
  const w = new TiffWriter(42);
  return w.finish(w.ifd(rgbStripFields(w, width, height)));
}

/** DNG: raw data and the JPEG preview in SubIFDs, a small RGB thumbnail in IFD0. */
export function dngPicture(jpeg) {
  const w = new TiffWriter(42);
  const cfa = cfaIfd(w);
  const strip = w.blob(jpeg);
  const preview = w.ifd([
    [0x00fe, LONG, 1, 1],
    [0x0103, SHORT, 1, 7],
    [0x0106, SHORT, 1, 6],
    [0x0111, LONG, 1, strip],
    [0x0115, SHORT, 1, 3],
    [0x0117, LONG, 1, jpeg.length],
  ]);
  const subs = w.longs([cfa, preview]);
  const fields = rgbStripFields(w, 32, 24);
  fields.push([0x00fe, LONG, 1, 1], [0x014a, LONG, 2, subs], [0xc612, 1, 4, 0x00010401]);
  return w.finish(w.ifd(fields));
}

/** CR2-like: the preview as IFD0's strip, then a small thumbnail IFD and the raw IFD. */
export function cr2Picture(jpeg) {
  const w = new TiffWriter(42);
  w.push(Buffer.from('CR\x02\0\0\0\0\0', 'latin1'));
  const raw = cfaIfd(w);
  const at = w.blob(jpeg);
  return w.finish(
    w.ifd(
      [
        [0x0103, SHORT, 1, 6],
        [0x0111, LONG, 1, at],
        [0x0117, LONG, 1, jpeg.length],
      ],
      raw,
    ),
  );
}

/** ARW-like: the preview as IFD0's JPEGInterchangeFormat; raw data in a SubIFD. */
export function arwPicture(jpeg) {
  const w = new TiffWriter(42);
  const cfa = cfaIfd(w);
  const at = w.blob(jpeg);
  return w.finish(
    w.ifd([
      [0x014a, LONG, 1, cfa],
      [0x0201, LONG, 1, at],
      [0x0202, LONG, 1, jpeg.length],
    ]),
  );
}

/** An IFD0 whose EXIF IFD holds `note` as its maker note, next to a raw SubIFD. */
function withMakerNote(magic, makeNote) {
  const w = new TiffWriter(magic);
  const cfa = cfaIfd(w);
  const noteAt = w.blob(Buffer.alloc(0));
  const note = makeNote(noteAt);
  w.blob(note);
  const exif = w.ifd([[0x927c, UNDEFINED, note.length, noteAt]]);
  return w.finish(
    w.ifd([
      [0x014a, LONG, 1, cfa],
      [0x8769, LONG, 1, exif],
    ]),
  );
}

/** A two-entry maker-note IFD (start and length tags, offsets from `base`) followed by `jpeg`. */
function noteIfdThenJpeg(header, startTag, lengthTag, jpeg, base = 0) {
  const ifd = Buffer.alloc(2 + 2 * 12 + 4);
  const jpegAt = header.length + ifd.length;
  ifd.writeUInt16LE(2, 0);
  [
    [startTag, base + jpegAt],
    [lengthTag, jpeg.length],
  ].forEach(([tag, value], i) => {
    ifd.writeUInt16LE(tag, 2 + i * 12);
    ifd.writeUInt16LE(LONG, 4 + i * 12);
    ifd.writeUInt32LE(1, 6 + i * 12);
    ifd.writeUInt32LE(value, 10 + i * 12);
  });
  return Buffer.concat([header, ifd, jpeg]);
}

/** NEF-like: a Nikon type-3 maker note whose own TIFF has a preview IFD (tag 0x0011). */
export function nefPicture(jpeg) {
  return withMakerNote(42, () => {
    const inner = new TiffWriter(42);
    const at = inner.blob(jpeg);
    const preview = inner.ifd([
      [0x0201, LONG, 1, at],
      [0x0202, LONG, 1, jpeg.length],
    ]);
    const first = inner.ifd([[0x0011, 13, 1, preview]]);
    return Buffer.concat([Buffer.from('Nikon\0\x02\x10\0\0', 'latin1'), inner.finish(first)]);
  });
}

/** PEF-like: a "PENTAX \0" maker note with PreviewImageStart (0x0004) and Length (0x0003). */
export function pefPicture(jpeg) {
  return withMakerNote(42, () => noteIfdThenJpeg(Buffer.from('PENTAX \0II', 'latin1'), 0x0004, 0x0003, jpeg));
}

/** ORF: Olympus magic and an "OLYMPUS\0" maker note whose CameraSettings IFD holds the preview. */
export function orfPicture(jpeg) {
  return withMakerNote(0x4f52, () => {
    const head = Buffer.alloc(30);
    head.write('OLYMPUS\0II\x03\0', 0, 'latin1');
    head.writeUInt16LE(1, 12);
    head.writeUInt16LE(0x2020, 14);
    head.writeUInt16LE(13, 16);
    head.writeUInt32LE(1, 18);
    head.writeUInt32LE(30, 22);
    return Buffer.concat([head, noteIfdThenJpeg(Buffer.alloc(0), 0x0101, 0x0102, jpeg, 30)]);
  });
}

/** RW2: Panasonic magic and the preview in IFD0 tag 0x002E. */
export function rw2Picture(jpeg) {
  const w = new TiffWriter(0x55);
  const at = w.blob(jpeg);
  return w.finish(w.ifd([[0x002e, UNDEFINED, jpeg.length, at]]));
}

/** RAF: Fujifilm's fixed header with the JPEG's offset at byte 84 and length at byte 88. */
export function rafPicture(jpeg) {
  const head = Buffer.alloc(148);
  head.write('FUJIFILMCCD-RAW 0201FF383501', 0, 'latin1');
  head.writeUInt32BE(head.length, 84);
  head.writeUInt32BE(jpeg.length, 88);
  return Buffer.concat([head, jpeg, Buffer.alloc(256)]);
}

function bmffBox(kind, body) {
  const head = Buffer.alloc(8);
  head.writeUInt32BE(body.length + 8, 0);
  head.write(kind, 4, 'latin1');
  return Buffer.concat([head, body]);
}

/** CR3: `ftyp crx` and the `PRVW` preview in Canon's preview uuid box. */
export function cr3Picture(jpeg) {
  const previewUuid = Buffer.from('eaf42b5e1c984b88b9fbb7dc406e4d16', 'hex');
  const prvw = bmffBox('PRVW', Buffer.concat([Buffer.alloc(16), jpeg]));
  return Buffer.concat([
    bmffBox('ftyp', Buffer.from('crx \0\0\0\x01crx isom', 'latin1')),
    bmffBox('uuid', Buffer.concat([previewUuid, Buffer.alloc(8), prvw])),
    bmffBox('mdat', Buffer.alloc(512)),
  ]);
}

/** One file per picture format the node renders from a container, keyed by file name. */
export function pictureContainerSet() {
  const jpeg = pictureFixture('quadrants.jpg');
  return [
    ['scan.tif', tiffPicture()],
    ['phone.heic', pictureFixture('quadrants-rotate90.heic')],
    ['camera.dng', dngPicture(jpeg)],
    ['camera.cr2', cr2Picture(jpeg)],
    ['camera.cr3', cr3Picture(jpeg)],
    ['camera.nef', nefPicture(jpeg)],
    ['camera.arw', arwPicture(jpeg)],
    ['camera.pef', pefPicture(jpeg)],
    ['camera.orf', orfPicture(jpeg)],
    ['camera.rw2', rw2Picture(jpeg)],
    ['camera.raf', rafPicture(jpeg)],
  ];
}
