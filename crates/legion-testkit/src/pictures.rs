//! Builders for the picture fixtures used by the `fs.thumb` tests: plain files in every format the
//! `image` crate writes, and TIFF and camera raw containers wrapped around real JPEGs.
//!
//! Every picture is a "quadrant" image: red top-left, green top-right, blue bottom-left, white
//! bottom-right. After `fs.thumb` applies orientation, [`quadrants_of`] reads the four corners
//! back, so a test can tell an upright picture from a rotated or mirrored one.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::len_without_is_empty,
    reason = "only tests call these, and a failure to build a fixture fails the test"
)]

use image::codecs::bmp::BmpEncoder;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, Frame, ImageEncoder, Rgb, RgbImage, RgbaImage};

pub const RED: [u8; 3] = [224, 16, 16];
pub const GREEN: [u8; 3] = [16, 192, 16];
pub const BLUE: [u8; 3] = [16, 16, 224];
pub const WHITE: [u8; 3] = [255, 255, 255];

/// The four corners of an upright quadrant picture: top-left, top-right, bottom-left,
/// bottom-right.
pub const UPRIGHT: [[u8; 3]; 4] = [RED, GREEN, BLUE, WHITE];

/// Orientation 6 (rotate 90° clockwise to display): the left column moves to the top row.
pub const ROTATED_CW: [[u8; 3]; 4] = [BLUE, RED, WHITE, GREEN];

/// Orientation 2 (mirror left-right).
pub const MIRRORED: [[u8; 3]; 4] = [GREEN, RED, WHITE, BLUE];

/// Orientation 8 (rotate 90° counter-clockwise to display).
pub const ROTATED_CCW: [[u8; 3]; 4] = [GREEN, WHITE, RED, BLUE];

/// The raw bytes of a picture of `width x height` in which every pixel is `pixel`.
pub fn solid(width: u32, height: u32, pixel: &[u8]) -> Vec<u8> {
    pixel.repeat(width as usize * height as usize)
}

/// A baseline JPEG of RGB `pixels`.
pub fn jpeg(pixels: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode(pixels, width, height, ExtendedColorType::Rgb8)
        .expect("encode jpeg");
    out
}

/// A PNG of raw `pixels` laid out as `color`.
pub fn png(pixels: &[u8], width: u32, height: u32, color: ExtendedColorType) -> Vec<u8> {
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(pixels, width, height, color)
        .expect("encode png");
    out
}

/// A lossless WebP of raw `pixels` laid out as `color`.
pub fn webp(pixels: &[u8], width: u32, height: u32, color: ExtendedColorType) -> Vec<u8> {
    let mut out = Vec::new();
    WebPEncoder::new_lossless(&mut out)
        .encode(pixels, width, height, color)
        .expect("encode webp");
    out
}

/// A BMP of raw `pixels` laid out as `color`.
pub fn bmp(pixels: &[u8], width: u32, height: u32, color: ExtendedColorType) -> Vec<u8> {
    let mut out = Vec::new();
    BmpEncoder::new(&mut out)
        .encode(pixels, width, height, color)
        .expect("encode bmp");
    out
}

/// A GIF with one frame of `width x height` for each RGBA colour.
pub fn gif(width: u32, height: u32, colors: &[[u8; 4]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = GifEncoder::new(&mut out);
    for color in colors {
        let frame = RgbaImage::from_raw(width, height, solid(width, height, color)).unwrap();
        encoder.encode_frame(Frame::new(frame)).expect("encode gif");
    }
    drop(encoder);
    out
}

/// A valid 7000x5000 RGB PNG of about 2 MiB, whose 105 MB of scanlines keep any decoder busy well
/// past a time limit of 50 ms.
pub fn slow_png() -> Vec<u8> {
    let (width, height) = (7000u32, 5000u32);
    let mut raw = vec![0u8; (width * height * 3) as usize];
    for (i, b) in raw.iter_mut().enumerate().step_by(97) {
        *b = (i % 251) as u8;
    }
    png(&raw, width, height, ExtendedColorType::Rgb8)
}

pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

/// An Adam7-interlaced black PNG in stored (uncompressed) blocks, which `image` cannot write.
/// `color_type` is PNG's: 2 for RGB, 6 for RGBA.
pub fn interlaced_png(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
    let channels: usize = if color_type == 6 { 4 } else { 3 };
    let bpp = channels * usize::from(bit_depth / 8);
    const PASSES: [(u32, u32, u32, u32); 7] = [
        (0, 0, 8, 8),
        (4, 0, 8, 8),
        (0, 4, 4, 8),
        (2, 0, 4, 4),
        (0, 2, 2, 4),
        (1, 0, 2, 2),
        (0, 1, 1, 2),
    ];
    let mut raw = Vec::new();
    for (x0, y0, dx, dy) in PASSES {
        if x0 >= width || y0 >= height {
            continue;
        }
        let pw = (width - x0).div_ceil(dx) as usize;
        let ph = (height - y0).div_ceil(dy) as usize;
        raw.resize(raw.len() + ph * (1 + pw * bpp), 0u8);
    }

    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.len().div_ceil(65535);
    for (i, block) in raw.chunks(65535).enumerate() {
        zlib.push(u8::from(i + 1 == blocks));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let push_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&out[start..]).to_be_bytes());
    };
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 1]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

/// A quadrant picture of `width x height`.
pub fn quadrant_image(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        let right = x >= width / 2;
        let bottom = y >= height / 2;
        Rgb(match (right, bottom) {
            (false, false) => RED,
            (true, false) => GREEN,
            (false, true) => BLUE,
            (true, true) => WHITE,
        })
    })
}

/// A baseline JPEG of a quadrant picture.
pub fn quadrant_jpeg(width: u32, height: u32) -> Vec<u8> {
    jpeg(quadrant_image(width, height).as_raw(), width, height, 90)
}

/// Inserts an EXIF APP1 segment carrying only `orientation` right after the SOI marker.
pub fn with_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II*\0");
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&[0, 0]);
    tiff.extend_from_slice(&0u32.to_le_bytes());
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff);
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
    out.extend_from_slice(&u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// Reads the colours near the four corners of a decoded thumbnail.
pub fn quadrants_of(img: &RgbImage) -> [[u8; 3]; 4] {
    let (w, h) = img.dimensions();
    let (x0, x1) = (w / 8, w - 1 - w / 8);
    let (y0, y1) = (h / 8, h - 1 - h / 8);
    [
        img.get_pixel(x0, y0).0,
        img.get_pixel(x1, y0).0,
        img.get_pixel(x0, y1).0,
        img.get_pixel(x1, y1).0,
    ]
}

/// True when every corner is within a JPEG/HEVC-sized tolerance of `expected`.
pub fn quadrants_match(actual: [[u8; 3]; 4], expected: [[u8; 3]; 4]) -> bool {
    actual.iter().zip(expected.iter()).all(|(a, e)| {
        a.iter()
            .zip(e.iter())
            .all(|(x, y)| (i16::from(*x) - i16::from(*y)).abs() <= 48)
    })
}

// TIFF field types.
pub const BYTE: u16 = 1;
pub const ASCII: u16 = 2;
pub const SHORT: u16 = 3;
pub const LONG: u16 = 4;
pub const UNDEFINED: u16 = 7;
pub const IFD: u16 = 13;

/// An append-only TIFF writer: blobs and IFDs are appended in the order written, so every offset
/// an IFD needs is known when it is written. Offsets count from the start of the buffer.
pub struct TiffWriter {
    pub bytes: Vec<u8>,
}

impl TiffWriter {
    /// Starts a little-endian TIFF with `magic` (42 for TIFF, 0x4F52 for ORF, 0x55 for RW2).
    pub fn new(magic: u16) -> Self {
        let mut bytes = b"II".to_vec();
        bytes.extend_from_slice(&magic.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        Self { bytes }
    }

    /// Appends `data` (word-aligned) and returns its offset.
    pub fn blob(&mut self, data: &[u8]) -> u32 {
        if self.bytes.len() % 2 == 1 {
            self.bytes.push(0);
        }
        let at = u32::try_from(self.bytes.len()).unwrap();
        self.bytes.extend_from_slice(data);
        at
    }

    /// Appends an array of SHORTs and returns its offset.
    pub fn shorts(&mut self, values: &[u16]) -> u32 {
        let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.blob(&data)
    }

    /// Appends an array of LONGs and returns its offset.
    pub fn longs(&mut self, values: &[u32]) -> u32 {
        let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.blob(&data)
    }

    /// Appends an IFD of `(tag, type, count, value-or-offset)` entries (sorted here) with the
    /// given next-IFD offset, and returns its offset. SHORT values that fit are stored inline.
    pub fn ifd(&mut self, entries: &[(u16, u16, u32, u32)], next: u32) -> u32 {
        let mut sorted = entries.to_vec();
        sorted.sort_by_key(|e| e.0);
        let mut data = Vec::new();
        data.extend_from_slice(&u16::try_from(sorted.len()).unwrap().to_le_bytes());
        for (tag, typ, count, value) in sorted {
            data.extend_from_slice(&tag.to_le_bytes());
            data.extend_from_slice(&typ.to_le_bytes());
            data.extend_from_slice(&count.to_le_bytes());
            if typ == SHORT && count == 1 {
                data.extend_from_slice(&u16::try_from(value).unwrap().to_le_bytes());
                data.extend_from_slice(&[0, 0]);
            } else {
                data.extend_from_slice(&value.to_le_bytes());
            }
        }
        data.extend_from_slice(&next.to_le_bytes());
        self.blob(&data)
    }

    /// Points the header at the first IFD.
    pub fn set_first_ifd(&mut self, at: u32) {
        self.bytes[4..8].copy_from_slice(&at.to_le_bytes());
    }

    pub fn len(&self) -> u32 {
        u32::try_from(self.bytes.len()).unwrap()
    }
}

/// Fields of an uncompressed 8-bit RGB IFD whose single strip is at `strip`.
fn rgb_strip_fields(w: &mut TiffWriter, img: &RgbImage) -> Vec<(u16, u16, u32, u32)> {
    let (width, height) = img.dimensions();
    let strip = w.blob(img.as_raw());
    let bps = w.shorts(&[8, 8, 8]);
    vec![
        (0x0100, LONG, 1, width),
        (0x0101, LONG, 1, height),
        (0x0102, SHORT, 3, bps),
        (0x0103, SHORT, 1, 1),
        (0x0106, SHORT, 1, 2),
        (0x0111, LONG, 1, strip),
        (0x0115, SHORT, 1, 3),
        (0x0116, LONG, 1, height),
        (0x0117, LONG, 1, u32::try_from(img.as_raw().len()).unwrap()),
    ]
}

/// An uncompressed 8-bit RGB TIFF of a quadrant picture with an optional orientation tag.
pub fn tiff_rgb8(width: u32, height: u32, orientation: Option<u16>) -> Vec<u8> {
    let img = quadrant_image(width, height);
    let mut w = TiffWriter::new(42);
    let mut fields = rgb_strip_fields(&mut w, &img);
    if let Some(o) = orientation {
        fields.push((0x0112, SHORT, 1, u32::from(o)));
    }
    let ifd0 = w.ifd(&fields, 0);
    w.set_first_ifd(ifd0);
    w.bytes
}

/// A 16-bit RGB TIFF of a quadrant picture written by the `image` crate's own encoder.
pub fn tiff_rgb16(width: u32, height: u32) -> Vec<u8> {
    let img = image::DynamicImage::ImageRgb8(quadrant_image(width, height)).into_rgb16();
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Tiff)
        .expect("encode tiff");
    out.into_inner()
}

/// `rows` rows of `row_bytes` zero bytes, PackBits-compressed one row at a time as TIFF requires.
pub fn packbits_zero_rows(row_bytes: usize, rows: usize) -> Vec<u8> {
    let mut row = Vec::new();
    let mut left = row_bytes;
    while left > 0 {
        let run = left.min(128);
        // A run of `run` copies of the next byte is written as 1 - run.
        row.push((1 - i16::try_from(run).unwrap()) as i8 as u8);
        row.push(0);
        left -= run;
    }
    row.repeat(rows)
}

/// A black 16-bit RGB TIFF in one PackBits strip whose BitsPerSample and SamplesPerPixel are
/// written as BYTE values, which the `tiff` crate accepts.
pub fn tiff_rgb16_byte_typed_fields(width: u32, height: u32) -> Vec<u8> {
    let strip = packbits_zero_rows(width as usize * 6, height as usize);
    let mut w = TiffWriter::new(42);
    let at = w.blob(&strip);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, width),
            (0x0101, LONG, 1, height),
            (0x0102, BYTE, 3, u32::from_le_bytes([16, 16, 16, 0])),
            (0x0103, SHORT, 1, 32773),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 1, at),
            (0x0115, BYTE, 1, 3),
            (0x0116, LONG, 1, height),
            (0x0117, LONG, 1, u32::try_from(strip.len()).unwrap()),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// A TIFF whose 128x96 IFD0 cannot be decoded, followed by IFD1 holding a 4000x3000 JPEG preview
/// (about 45 MiB to decode). `ifd0_compression` 99 is a scheme no decoder knows; with 1, the
/// strip is simply far too short for the picture.
pub fn tiff_broken_ifd0_with_large_preview(ifd0_compression: u16) -> Vec<u8> {
    let jpeg = quadrant_jpeg(4000, 3000);
    let mut w = TiffWriter::new(42);
    let jpeg_at = w.blob(&jpeg);
    let ifd1 = w.ifd(
        &[
            (0x0201, LONG, 1, jpeg_at),
            (0x0202, LONG, 1, u32::try_from(jpeg.len()).unwrap()),
        ],
        0,
    );
    let strip = w.blob(&[0u8; 64]);
    let bps = w.shorts(&[8, 8, 8]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, 128),
            (0x0101, LONG, 1, 96),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, u32::from(ifd0_compression)),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 1, strip),
            (0x0115, SHORT, 1, 3),
            (0x0116, LONG, 1, 96),
            (0x0117, LONG, 1, 64),
        ],
        ifd1,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// A DNG-like TIFF (to be named `.dng`) whose only preview is a 160x120 JPEG with no scan data
/// the decoder accepts, over a black 2000x1500 16-bit RGB IFD0 picture in PackBits. The preview
/// is tried first and fails; the IFD0 picture needs far more than the preview did.
pub fn dng_broken_preview_over_plain_picture() -> Vec<u8> {
    let (width, height) = (2000u32, 1500u32);
    let mut preview = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    preview.extend_from_slice(&120u16.to_be_bytes());
    preview.extend_from_slice(&160u16.to_be_bytes());
    preview.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    preview.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
    preview.resize(600, 0x55);
    preview.extend_from_slice(&[0xFF, 0xD9]);
    let strip = packbits_zero_rows(width as usize * 6, height as usize);
    let mut w = TiffWriter::new(42);
    let preview_at = w.blob(&preview);
    let strip_at = w.blob(&strip);
    let bps = w.shorts(&[16, 16, 16]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, width),
            (0x0101, LONG, 1, height),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, 32773),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 1, strip_at),
            (0x0115, SHORT, 1, 3),
            (0x0116, LONG, 1, height),
            (0x0117, LONG, 1, u32::try_from(strip.len()).unwrap()),
            (0x0201, LONG, 1, preview_at),
            (0x0202, LONG, 1, u32::try_from(preview.len()).unwrap()),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// An uncompressed 8-bit RGB TIFF of a quadrant picture stored in `tile` x `tile` tiles, padded
/// with black where the tiles overhang the picture as the format allows.
pub fn tiff_tiled_rgb8(width: u32, height: u32, tile: u32) -> Vec<u8> {
    let img = quadrant_image(width, height);
    let mut w = TiffWriter::new(42);
    let (mut offsets, mut counts) = (Vec::new(), Vec::new());
    for ty in 0..height.div_ceil(tile) {
        for tx in 0..width.div_ceil(tile) {
            let mut data = Vec::with_capacity((tile * tile * 3) as usize);
            for y in ty * tile..(ty + 1) * tile {
                for x in tx * tile..(tx + 1) * tile {
                    let px = if x < width && y < height {
                        img.get_pixel(x, y).0
                    } else {
                        [0; 3]
                    };
                    data.extend_from_slice(&px);
                }
            }
            offsets.push(w.blob(&data));
            counts.push(u32::try_from(data.len()).unwrap());
        }
    }
    let n = u32::try_from(offsets.len()).unwrap();
    // One LONG is stored in the entry itself rather than pointed at.
    let (offsets_at, counts_at) = if n == 1 {
        (offsets[0], counts[0])
    } else {
        (w.longs(&offsets), w.longs(&counts))
    };
    let bps = w.shorts(&[8, 8, 8]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, width),
            (0x0101, LONG, 1, height),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, 1),
            (0x0106, SHORT, 1, 2),
            (0x0115, SHORT, 1, 3),
            (0x0142, LONG, 1, tile),
            (0x0143, LONG, 1, tile),
            (0x0144, LONG, n, offsets_at),
            (0x0145, LONG, n, counts_at),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// An uncompressed 8-bit RGB TIFF of a quadrant picture with each colour in its own strip
/// (PlanarConfiguration 2), which the decoder handles and the layout check must let through.
pub fn tiff_planar_strips_rgb8(width: u32, height: u32) -> Vec<u8> {
    let img = quadrant_image(width, height);
    let mut w = TiffWriter::new(42);
    let (mut offsets, mut counts) = (Vec::new(), Vec::new());
    for channel in 0..3 {
        let plane: Vec<u8> = img.pixels().map(|p| p.0[channel]).collect();
        offsets.push(w.blob(&plane));
        counts.push(u32::try_from(plane.len()).unwrap());
    }
    let offsets_at = w.longs(&offsets);
    let counts_at = w.longs(&counts);
    let bps = w.shorts(&[8, 8, 8]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, width),
            (0x0101, LONG, 1, height),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, 1),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 3, offsets_at),
            (0x0115, SHORT, 1, 3),
            (0x0116, LONG, 1, height),
            (0x0117, LONG, 3, counts_at),
            (0x011C, SHORT, 1, 2),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// A 1x65535 RGB TIFF in tiles 65535 pixels wide and 16 rows tall, all 4096 of them pointing at
/// one PackBits run of zeros: an 80 KiB file whose picture is 192 KiB but whose padded tiles
/// decode to 12 GiB.
pub fn tiff_tile_padding_bomb() -> Vec<u8> {
    let (side, rows) = (65535u32, 16u32);
    let tile = packbits_zero_rows(side as usize * 3, rows as usize);
    let mut w = TiffWriter::new(42);
    let tile_at = w.blob(&tile);
    let n = side.div_ceil(rows);
    let offsets = w.longs(&vec![tile_at; n as usize]);
    let counts = w.longs(&vec![u32::try_from(tile.len()).unwrap(); n as usize]);
    let bps = w.shorts(&[8, 8, 8]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, 1),
            (0x0101, LONG, 1, side),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, 32773),
            (0x0106, SHORT, 1, 2),
            (0x0115, SHORT, 1, 3),
            (0x0142, LONG, 1, side),
            (0x0143, LONG, 1, rows),
            (0x0144, LONG, n, offsets),
            (0x0145, LONG, n, counts),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// A 10000x1 RGB TIFF with 10000 samples per pixel (9997 of them extra), which the decoder
/// would read as one 100 MB row of a picture it treats as 40 KB.
pub fn tiff_ten_thousand_samples() -> Vec<u8> {
    let samples = 10_000u16;
    let mut w = TiffWriter::new(42);
    let strip = w.blob(&[0u8; 64]);
    let extra = w.shorts(&vec![1; usize::from(samples - 3)]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, 10_000),
            (0x0101, LONG, 1, 1),
            (0x0102, SHORT, 1, 8),
            (0x0103, SHORT, 1, 1),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 1, strip),
            (0x0115, SHORT, 1, u32::from(samples)),
            (0x0116, LONG, 1, 1),
            (0x0117, LONG, 1, 64),
            (0x0152, SHORT, u32::from(samples - 3), extra),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// The lossless-JPEG (SOF3) header that Canon and others use for raw sensor strips; decoders for
/// previews must refuse it.
pub fn lossless_jpeg_strip(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0E, 14];
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[2, 1, 0x11, 0, 2, 0x11, 0]);
    out.resize(4096, 0x5A);
    out
}

/// A raw sensor IFD (CFA photometric, lossless JPEG strip).
fn cfa_ifd(w: &mut TiffWriter) -> u32 {
    let strip = w.blob(&lossless_jpeg_strip(6000, 4000));
    w.ifd(
        &[
            (0x00FE, LONG, 1, 0),
            (0x0100, LONG, 1, 6000),
            (0x0101, LONG, 1, 4000),
            (0x0102, SHORT, 1, 14),
            (0x0103, SHORT, 1, 7),
            (0x0106, SHORT, 1, 32803),
            (0x0111, LONG, 1, strip),
            (0x0115, SHORT, 1, 1),
            (0x0117, LONG, 1, 4096),
        ],
        0,
    )
}

/// A JPEG preview IFD (compression 7, YCbCr) holding `jpeg` in one strip.
fn jpeg_strip_ifd(w: &mut TiffWriter, jpeg: &[u8], width: u32, height: u32) -> u32 {
    let strip = w.blob(jpeg);
    w.ifd(
        &[
            (0x00FE, LONG, 1, 1),
            (0x0100, LONG, 1, width),
            (0x0101, LONG, 1, height),
            (0x0103, SHORT, 1, 7),
            (0x0106, SHORT, 1, 6),
            (0x0111, LONG, 1, strip),
            (0x0115, SHORT, 1, 3),
            (0x0117, LONG, 1, u32::try_from(jpeg.len()).unwrap()),
        ],
        0,
    )
}

/// A plain JPEG-in-TIFF (compression 7) of a quadrant picture in one strip, as scanners write.
pub fn tiff_jpeg_strip(width: u32, height: u32) -> Vec<u8> {
    let jpeg = quadrant_jpeg(width, height);
    let mut w = TiffWriter::new(42);
    let ifd0 = jpeg_strip_ifd(&mut w, &jpeg, width, height);
    w.set_first_ifd(ifd0);
    w.bytes
}

/// DNG: a small uncompressed RGB thumbnail in IFD0, raw CFA data and a JPEG preview in SubIFDs.
/// `preview` is `None` for a DNG whose only rendering is the IFD0 thumbnail.
pub fn dng(preview: Option<(u32, u32)>, orientation: u16) -> Vec<u8> {
    let mut w = TiffWriter::new(42);
    let cfa = cfa_ifd(&mut w);
    let mut subs = vec![cfa];
    if let Some((pw, ph)) = preview {
        let jpeg = quadrant_jpeg(pw, ph);
        subs.push(jpeg_strip_ifd(&mut w, &jpeg, pw, ph));
    }
    let subs_at = w.longs(&subs);
    let thumb = quadrant_image(32, 24);
    let mut fields = rgb_strip_fields(&mut w, &thumb);
    fields.extend([
        (0x00FE, LONG, 1, 1),
        (0x0112, SHORT, 1, u32::from(orientation)),
        (0x014A, LONG, u32::try_from(subs.len()).unwrap(), subs_at),
        (0xC612, BYTE, 4, 0x0001_0401),
    ]);
    if subs.len() == 1 {
        // One SubIFD: the value field holds the offset itself.
        let last = fields.len() - 2;
        fields[last] = (0x014A, LONG, 1, cfa);
    }
    let ifd0 = w.ifd(&fields, 0);
    w.set_first_ifd(ifd0);
    w.bytes
}

/// CR2-like: IFD0 holds the large preview as a JPEG strip with the orientation, IFD1 the small
/// thumbnail as JPEGInterchangeFormat, and the raw data is a lossless-JPEG strip in IFD3.
pub fn cr2(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let mut w = TiffWriter::new(42);
    w.bytes.extend_from_slice(b"CR\x02\0\0\0\0\0");
    let raw_strip = w.blob(&lossless_jpeg_strip(6000, 4000));
    let ifd3 = w.ifd(
        &[
            (0x0103, SHORT, 1, 6),
            (0x0111, LONG, 1, raw_strip),
            (0x0117, LONG, 1, 4096),
        ],
        0,
    );
    let small = quadrant_jpeg(160, 120);
    let small_at = w.blob(&small);
    let ifd2 = w.ifd(&[(0x0100, LONG, 1, 1), (0x0101, LONG, 1, 1)], ifd3);
    let ifd1 = w.ifd(
        &[
            (0x0201, LONG, 1, small_at),
            (0x0202, LONG, 1, u32::try_from(small.len()).unwrap()),
        ],
        ifd2,
    );
    let big = quadrant_jpeg(preview.0, preview.1);
    let big_at = w.blob(&big);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, preview.0),
            (0x0101, LONG, 1, preview.1),
            (0x0103, SHORT, 1, 6),
            (0x0111, LONG, 1, big_at),
            (0x0112, SHORT, 1, u32::from(orientation)),
            (0x0117, LONG, 1, u32::try_from(big.len()).unwrap()),
        ],
        ifd1,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// ARW-like: IFD0 holds the preview as JPEGInterchangeFormat; raw data is in a SubIFD.
pub fn arw(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let mut w = TiffWriter::new(42);
    let cfa = cfa_ifd(&mut w);
    let jpeg = quadrant_jpeg(preview.0, preview.1);
    let at = w.blob(&jpeg);
    let ifd0 = w.ifd(
        &[
            (0x0112, SHORT, 1, u32::from(orientation)),
            (0x014A, LONG, 1, cfa),
            (0x0201, LONG, 1, at),
            (0x0202, LONG, 1, u32::try_from(jpeg.len()).unwrap()),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// An EXIF IFD holding one maker note, linked from an IFD0 with `orientation`, plus a raw SubIFD.
fn with_maker_note(magic: u16, note: impl FnOnce(u32) -> Vec<u8>, orientation: u16) -> Vec<u8> {
    let mut w = TiffWriter::new(magic);
    let cfa = cfa_ifd(&mut w);
    if w.bytes.len() % 2 == 1 {
        w.bytes.push(0);
    }
    let note_at = w.len();
    let note_bytes = note(note_at);
    w.blob(&note_bytes);
    let exif = w.ifd(
        &[(
            0x927C,
            UNDEFINED,
            u32::try_from(note_bytes.len()).unwrap(),
            note_at,
        )],
        0,
    );
    let ifd0 = w.ifd(
        &[
            (0x0112, SHORT, 1, u32::from(orientation)),
            (0x014A, LONG, 1, cfa),
            (0x8769, LONG, 1, exif),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// NEF-like: a Nikon type-3 maker note whose inner TIFF has a preview IFD (tag 0x0011).
pub fn nef(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let jpeg = quadrant_jpeg(preview.0, preview.1);
    with_maker_note(
        42,
        |_| {
            let mut inner = TiffWriter::new(42);
            let at = inner.blob(&jpeg);
            let preview_ifd = inner.ifd(
                &[
                    (0x0201, LONG, 1, at),
                    (0x0202, LONG, 1, u32::try_from(jpeg.len()).unwrap()),
                ],
                0,
            );
            let ifd = inner.ifd(&[(0x0011, IFD, 1, preview_ifd)], 0);
            inner.set_first_ifd(ifd);
            let mut note = b"Nikon\0\x02\x10\0\0".to_vec();
            note.extend_from_slice(&inner.bytes);
            note
        },
        orientation,
    )
}

/// A maker-note IFD written at `ifd_rel` inside a note, with LONG entries and offsets relative
/// to the note's start; the JPEG follows the IFD.
fn note_ifd_then_jpeg(header: &[u8], tags: (u16, u16), jpeg: &[u8], start_first: bool) -> Vec<u8> {
    let mut note = header.to_vec();
    let ifd_rel = u32::try_from(note.len()).unwrap();
    let jpeg_rel = ifd_rel + 2 + 2 * 12 + 4;
    let (start_tag, len_tag) = tags;
    let mut entries = [
        (start_tag, jpeg_rel),
        (len_tag, u32::try_from(jpeg.len()).unwrap()),
    ];
    if !start_first {
        entries.reverse();
    }
    note.extend_from_slice(&2u16.to_le_bytes());
    for (tag, value) in entries {
        note.extend_from_slice(&tag.to_le_bytes());
        note.extend_from_slice(&LONG.to_le_bytes());
        note.extend_from_slice(&1u32.to_le_bytes());
        note.extend_from_slice(&value.to_le_bytes());
    }
    note.extend_from_slice(&0u32.to_le_bytes());
    note.extend_from_slice(jpeg);
    note
}

/// PEF-like: a "PENTAX \0" maker note with PreviewImageStart (0x0004) and Length (0x0003).
pub fn pef(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let jpeg = quadrant_jpeg(preview.0, preview.1);
    with_maker_note(
        42,
        |_| note_ifd_then_jpeg(b"PENTAX \0II", (0x0004, 0x0003), &jpeg, false),
        orientation,
    )
}

/// ORF: Olympus magic and an "OLYMPUS\0" maker note with the preview in its IFD (tags 0x0101 and
/// 0x0102, as the CameraSettings IFD carries them).
pub fn orf(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let jpeg = quadrant_jpeg(preview.0, preview.1);
    with_maker_note(
        0x4F52,
        |_| {
            // Maker-note IFD at +12 with one CameraSettings entry pointing at a sub-IFD at +30.
            let mut note = b"OLYMPUS\0II\x03\0".to_vec();
            note.extend_from_slice(&1u16.to_le_bytes());
            note.extend_from_slice(&0x2020u16.to_le_bytes());
            note.extend_from_slice(&IFD.to_le_bytes());
            note.extend_from_slice(&1u32.to_le_bytes());
            note.extend_from_slice(&30u32.to_le_bytes());
            note.extend_from_slice(&0u32.to_le_bytes());
            let settings = note_ifd_then_jpeg(&[], (0x0101, 0x0102), &jpeg, true);
            // `note_ifd_then_jpeg` computed offsets from its own start (0); shift them by 30.
            let mut settings = settings;
            for i in 0..2 {
                let at = 2 + i * 12;
                let tag = u16::from_le_bytes([settings[at], settings[at + 1]]);
                if tag == 0x0101 {
                    let v = u32::from_le_bytes(settings[at + 8..at + 12].try_into().unwrap());
                    settings[at + 8..at + 12].copy_from_slice(&(v + 30).to_le_bytes());
                }
            }
            note.extend_from_slice(&settings);
            note
        },
        orientation,
    )
}

/// RW2: Panasonic magic and the preview in tag 0x002E of IFD0, carrying its own EXIF
/// orientation; IFD0 has no orientation tag.
pub fn rw2(preview: (u32, u32), exif_orientation: u16) -> Vec<u8> {
    let jpeg = with_exif_orientation(&quadrant_jpeg(preview.0, preview.1), exif_orientation);
    let mut w = TiffWriter::new(0x55);
    let at = w.blob(&jpeg);
    let ifd0 = w.ifd(
        &[(0x002E, UNDEFINED, u32::try_from(jpeg.len()).unwrap(), at)],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// RAF: Fujifilm's fixed header with the JPEG offset at byte 84 and length at byte 88; the
/// orientation lives in the JPEG's EXIF.
pub fn raf(preview: (u32, u32), exif_orientation: u16) -> Vec<u8> {
    let jpeg = with_exif_orientation(&quadrant_jpeg(preview.0, preview.1), exif_orientation);
    let mut out = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
    out.resize(148, 0);
    let at = u32::try_from(out.len()).unwrap();
    out[84..88].copy_from_slice(&at.to_be_bytes());
    out[88..92].copy_from_slice(&u32::try_from(jpeg.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&jpeg);
    out.extend_from_slice(&[0u8; 256]);
    out
}

fn bmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// An ISO full box: version, no flags, then `body`.
fn full_box(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, 0, 0, 0];
    b.extend_from_slice(body);
    bmff_box(kind, &b)
}

/// A HEIF file whose `meta` box names a still-picture handler and item 1 as primary, then holds
/// `children`. There is no picture: the file only exercises the catalogue.
pub fn heic_catalogue(children: &[Vec<u8>]) -> Vec<u8> {
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut meta = full_box(b"hdlr", 0, &hdlr);
    meta.extend(full_box(b"pitm", 0, &1u16.to_be_bytes()));
    meta.extend(children.concat());
    let mut file = bmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    file.extend(full_box(b"meta", 0, &meta));
    file
}

/// A HEIF catalogue whose `ipma` lists `entries` distinct items with no properties: 3 bytes each
/// up to 65535 entries, 5 after. `heic-rs` merges the entries by a linear search per entry.
pub fn heic_ipma_entries(entries: u32) -> Vec<u8> {
    let wide = entries > 65535;
    let mut body = entries.to_be_bytes().to_vec();
    for id in 1..=entries {
        if wide {
            body.extend_from_slice(&id.to_be_bytes());
        } else {
            body.extend_from_slice(&u16::try_from(id).unwrap().to_be_bytes());
        }
        body.push(0);
    }
    let ipma = full_box(b"ipma", u8::from(wide), &body);
    heic_catalogue(&[bmff_box(b"iprp", &ipma)])
}

fn uuid_box(uuid: &[u8; 16], body: &[u8]) -> Vec<u8> {
    let mut inner = uuid.to_vec();
    inner.extend_from_slice(body);
    bmff_box(b"uuid", &inner)
}

const CR3_CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];
const CR3_PREVIEW_UUID: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];

/// CR3: `THMB` (160x120) in Canon's metadata uuid inside `moov`, orientation in `CMT1`, and the
/// `PRVW` preview in its own top-level uuid.
pub fn cr3(preview: (u32, u32), orientation: u16) -> Vec<u8> {
    let mut cmt1 = TiffWriter::new(42);
    let ifd = cmt1.ifd(&[(0x0112, SHORT, 1, u32::from(orientation))], 0);
    cmt1.set_first_ifd(ifd);
    let mut thmb = vec![0u8; 16];
    thmb.extend_from_slice(&quadrant_jpeg(160, 120));
    let mut canon = bmff_box(b"CMT1", &cmt1.bytes);
    canon.extend_from_slice(&bmff_box(b"THMB", &thmb));
    let moov = bmff_box(b"moov", &uuid_box(&CR3_CANON_UUID, &canon));
    let mut prvw = vec![0u8; 16];
    prvw.extend_from_slice(&quadrant_jpeg(preview.0, preview.1));
    let mut preview_body = vec![0u8; 8];
    preview_body.extend_from_slice(&bmff_box(b"PRVW", &prvw));

    let mut file = bmff_box(b"ftyp", b"crx \0\0\0\x01crx isom");
    file.extend_from_slice(&moov);
    file.extend_from_slice(&uuid_box(&CR3_PREVIEW_UUID, &preview_body));
    file.extend_from_slice(&bmff_box(b"mdat", &[0u8; 512]));
    file
}

/// One synthetic raw container per layout, all with a `w x h` preview and orientation 6 (stored
/// in the container, or in the preview's EXIF where the camera puts it there).
pub fn raw_set(w: u32, h: u32) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("camera.dng", dng(Some((w, h)), 6)),
        ("camera.cr2", cr2((w, h), 6)),
        ("camera.cr3", cr3((w, h), 6)),
        ("camera.nef", nef((w, h), 6)),
        ("camera.arw", arw((w, h), 6)),
        ("camera.pef", pef((w, h), 6)),
        ("camera.orf", orf((w, h), 6)),
        ("camera.rw2", rw2((w, h), 6)),
        ("camera.raf", raf((w, h), 6)),
    ]
}

/// A JPEG whose header promises a `width x height` progressive 4:4:4 frame from a tiny body (the
/// decoder allocates for the full frame): an honest but expensive preview, used to check the
/// NEEDS_CAP retry and the decode limits.
pub fn progressive_444_header_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00]);
    out.extend_from_slice(&[16u8; 64]);
    out.extend_from_slice(&[0xFF, 0xC2, 0x00, 17, 8]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.push(3);
    out.extend_from_slice(&[1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x00]);
    out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x10]);
    out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

/// An ARW-like container around arbitrary preview bytes.
pub fn arw_around(jpeg: &[u8]) -> Vec<u8> {
    let mut w = TiffWriter::new(42);
    let cfa = cfa_ifd(&mut w);
    let at = w.blob(jpeg);
    let ifd0 = w.ifd(
        &[
            (0x014A, LONG, 1, cfa),
            (0x0201, LONG, 1, at),
            (0x0202, LONG, 1, u32::try_from(jpeg.len()).unwrap()),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    w.bytes
}

/// Container structures built to waste effort: IFD cycles, absurd entry counts, previews past the
/// end of the file, SubIFD fan-out, and box loops. Every one must end in a clean error.
pub fn hostile_set() -> Vec<(&'static str, Vec<u8>)> {
    let mut out = Vec::new();

    // IFD0 links to itself and lists itself as its own SubIFD and EXIF IFD.
    let mut w = TiffWriter::new(42);
    let at = w.len() + if w.bytes.len() % 2 == 1 { 1 } else { 0 };
    w.ifd(&[(0x014A, LONG, 1, at), (0x8769, LONG, 1, at)], at);
    w.set_first_ifd(at);
    out.push(("cycle.dng", w.bytes));

    // An IFD that claims 65535 entries.
    let mut b = b"II*\0\x08\0\0\0".to_vec();
    b.extend_from_slice(&0xFFFFu16.to_le_bytes());
    b.extend_from_slice(&[0u8; 64]);
    out.push(("entries.nef", b));

    // A preview whose offset and length point past the end of the file.
    let mut w = TiffWriter::new(42);
    let ifd0 = w.ifd(
        &[
            (0x0201, LONG, 1, 0x7FFF_FFF0),
            (0x0202, LONG, 1, 0x0FFF_FFFF),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    out.push(("past-end.arw", w.bytes));

    // A thousand SubIFD offsets, all pointing at the same empty IFD.
    let mut w = TiffWriter::new(42);
    let empty = w.ifd(&[], 0);
    let subs = w.longs(&[empty; 1000]);
    let ifd0 = w.ifd(&[(0x014A, LONG, 1000, subs)], 0);
    w.set_first_ifd(ifd0);
    out.push(("fanout.dng", w.bytes));

    // A preview that is not a JPEG at all.
    let mut w = TiffWriter::new(42);
    let junk = w.blob(&[0x42u8; 2048]);
    let ifd0 = w.ifd(&[(0x0201, LONG, 1, junk), (0x0202, LONG, 1, 2048)], 0);
    w.set_first_ifd(ifd0);
    out.push(("not-jpeg.cr2", w.bytes));

    // CR3 whose moov box declares a size far beyond the file.
    let mut cr3 = bmff_box(b"ftyp", b"crx \0\0\0\x01crx isom");
    cr3.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    cr3.extend_from_slice(b"moov");
    cr3.extend_from_slice(&[0u8; 64]);
    out.push(("huge-box.cr3", cr3));

    // RAF whose preview offset is inside the header.
    let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
    raf.resize(160, 0);
    raf[84..88].copy_from_slice(&4u32.to_be_bytes());
    raf[88..92].copy_from_slice(&64u32.to_be_bytes());
    out.push(("inside-header.raf", raf));

    // A TIFF whose IFD0 claims a 65535 x 65535 16-bit RGB picture in a tiny file.
    let mut w = TiffWriter::new(42);
    let bps = w.shorts(&[16, 16, 16]);
    let ifd0 = w.ifd(
        &[
            (0x0100, LONG, 1, 65535),
            (0x0101, LONG, 1, 65535),
            (0x0102, SHORT, 3, bps),
            (0x0103, SHORT, 1, 1),
            (0x0106, SHORT, 1, 2),
            (0x0111, LONG, 1, 8),
            (0x0115, SHORT, 1, 3),
            (0x0117, LONG, 1, 16),
        ],
        0,
    );
    w.set_first_ifd(ifd0);
    out.push(("giant.tif", w.bytes));

    out
}
