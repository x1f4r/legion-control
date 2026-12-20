//! Finds the JPEG previews that camera raw files carry, without touching raw sensor data.
//!
//! Nearly every camera writes ordinary JPEG renderings into its raw files: a small thumbnail
//! (usually 160x120), often a screen-sized preview, and sometimes a full-size one. `fs.thumb`
//! shows those instead of demosaicing the sensor data, which would be slow, memory-hungry and
//! camera-specific. This module only *locates* them: it walks the container with bounded
//! positional reads and returns byte ranges. The caller checks every range as an ordinary JPEG
//! through the same header probe, memory estimate and decode limits as a top-level picture.
//!
//! Layouts understood:
//!
//! - TIFF-based raws (DNG, CR2, NEF, ARW, PEF, SRW, DCR, KDC) and plain TIFF: IFD0 and its chain,
//!   SubIFDs, the EXIF IFD, and the Nikon, Olympus and Pentax maker notes (Pentax DNGs keep theirs
//!   in DNGPrivateData). A preview is either a
//!   `JPEGInterchangeFormat` pair or a single-strip IFD with JPEG compression (6 or 7) whose
//!   photometric interpretation is not raw sensor data (CFA or LinearRaw).
//! - ORF (`IIRO`, `IIRS`, `MMOR`) and RW2 (`IIU\0`): TIFF with a vendor magic number; RW2 adds the
//!   `JpgFromRaw` tag (0x002E) in IFD0.
//! - RAF: the JPEG offset and length in Fujifilm's fixed big-endian header.
//! - CR3: ISO base media boxes; `THMB` and `PRVW` inside Canon's uuid boxes, orientation from the
//!   TIFF in `CMT1`.
//!
//! The orientation returned is the container's (TIFF IFD0 or CR3 `CMT1`), which applies to the
//! previews as stored. When the container has none, the caller falls back to the preview's own
//! EXIF orientation (RAF and RW2 previews carry one).
//!
//! Hostile input: every offset and length is checked against the file length with overflow-safe
//! arithmetic; IFD entry counts, IFD visits, box counts, candidate counts and the total metadata
//! bytes read are capped; visited IFDs are remembered so cycles end. A malformed sub-structure
//! (a maker note, a SubIFD) is skipped rather than failing the whole file, and only I/O errors on
//! the file itself are reported.

use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};

use image::metadata::Orientation;

/// Largest embedded preview the caller may read into memory (32 MiB; full-size previews of 60 MP
/// cameras are 10-25 MiB).
pub(crate) const MAX_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
/// Smallest byte range worth treating as a JPEG preview.
const MIN_PREVIEW_BYTES: u64 = 128;
/// Total metadata bytes the locator may read (IFD tables, maker-note headers, box headers).
const MAX_METADATA_READ_BYTES: u64 = 4 * 1024 * 1024;
/// Total positional reads the locator may issue, so a crafted file cannot spin on tiny reads.
const MAX_READS: u32 = 4096;
/// IFDs visited per file across all chains, SubIFDs and maker notes.
const MAX_IFDS: usize = 64;
/// Entries read from one IFD (real raw IFDs have well under 200).
const MAX_IFD_ENTRIES: usize = 512;
/// SubIFD pointers followed from one IFD.
const MAX_SUB_IFDS: usize = 16;
/// Next-IFD links followed along one chain.
const MAX_CHAIN_LINKS: usize = 8;
/// Preview candidates collected per file.
const MAX_CANDIDATES: usize = 16;
/// Boxes read per CR3 nesting level.
const MAX_BOXES: usize = 256;

const TAG_NEW_SUBFILE_TYPE: u16 = 0x00FE;
const TAG_IMAGE_WIDTH: u16 = 0x0100;
const TAG_IMAGE_LENGTH: u16 = 0x0101;
const TAG_BITS_PER_SAMPLE: u16 = 0x0102;
const TAG_COMPRESSION: u16 = 0x0103;
const TAG_PHOTOMETRIC: u16 = 0x0106;
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_SAMPLES_PER_PIXEL: u16 = 0x0115;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_ROWS_PER_STRIP: u16 = 0x0116;
const TAG_PLANAR_CONFIGURATION: u16 = 0x011C;
const TAG_TILE_WIDTH: u16 = 0x0142;
const TAG_TILE_LENGTH: u16 = 0x0143;
const TAG_TILE_OFFSETS: u16 = 0x0144;
const TAG_TILE_BYTE_COUNTS: u16 = 0x0145;
/// Fields the TIFF decoder reads in full while opening IFD0 that hold one value, or one per
/// sample: NewSubfileType, ImageWidth, ImageLength, BitsPerSample, Compression, Photometric,
/// FillOrder, Orientation, SamplesPerPixel, RowsPerStrip, PlanarConfiguration, Predictor,
/// TileWidth, TileLength, ExtraSamples, SampleFormat, YCbCrSubSampling.
const DECODER_SHORT_FIELDS: [u16; 17] = [
    0x00FE, 0x0100, 0x0101, 0x0102, 0x0103, 0x0106, 0x010A, 0x0112, 0x0115, 0x0116, 0x011C, 0x013D,
    0x0142, 0x0143, 0x0152, 0x0153, 0x0212,
];
/// Most values any field in [`DECODER_SHORT_FIELDS`] may hold: at most five samples, with room
/// for writers that pad.
const MAX_SHORT_FIELD_VALUES: u32 = 16;
/// Compression schemes IFD0 may use: none, LZW, Deflate (both codes) and PackBits. JPEG-in-TIFF
/// (6 and 7) is excluded because the inner JPEG decoder is not given the picture's limits.
const DECODABLE_COMPRESSIONS: [u32; 5] = [1, 5, 8, 32946, 32773];
/// Most samples per pixel a picture uses (CMYK with alpha).
const MAX_SAMPLES_PER_PIXEL: u32 = 5;
/// Tiles may exceed the picture (they are padded to multiples of 16), but never by more than
/// this much: one padded tile is decoded whole, so its size, not the picture's, sets the cost.
const MAX_TILE_SIDE_BEYOND_PICTURE: u32 = 1024;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_JPEG_IF_OFFSET: u16 = 0x0201;
const TAG_JPEG_IF_LENGTH: u16 = 0x0202;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_MAKER_NOTE: u16 = 0x927C;
const TAG_RW2_JPG_FROM_RAW: u16 = 0x002E;
const TAG_DNG_VERSION: u16 = 0xC612;
const TAG_CFA_PATTERN: u16 = 0x828E;
const TAG_NIKON_PREVIEW_IFD: u16 = 0x0011;
const TAG_OLYMPUS_CAMERA_SETTINGS: u16 = 0x2020;
const TAG_OLYMPUS_THUMBNAIL: u16 = 0x0100;
const TAG_OLYMPUS_PREVIEW_START_OLD: u16 = 0x0088;
const TAG_OLYMPUS_PREVIEW_LENGTH_OLD: u16 = 0x0089;
const TAG_OLYMPUS_PREVIEW_START: u16 = 0x0101;
const TAG_OLYMPUS_PREVIEW_LENGTH: u16 = 0x0102;
const TAG_PENTAX_PREVIEW_LENGTH: u16 = 0x0003;
const TAG_PENTAX_PREVIEW_START: u16 = 0x0004;
/// DNGPrivateData: in-camera Pentax DNGs store the whole maker note here.
const TAG_DNG_PRIVATE_DATA: u16 = 0xC634;

/// TIFF photometric interpretations that mark raw sensor data rather than a picture.
const PHOTOMETRIC_CFA: u32 = 32803;
const PHOTOMETRIC_LINEAR_RAW: u32 = 34892;

/// Canon's metadata box inside `moov` (holds `CMT1`..`CMT4` and `THMB`).
const CR3_CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];
/// Canon's top-level preview box (holds `PRVW`).
const CR3_PREVIEW_UUID: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];

/// The raw container family, decided from magic bytes alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawLayout {
    /// TIFF (`II*\0` or `MM\0*`): plain TIFF, DNG, CR2, NEF, ARW, PEF, SRW and others.
    Tiff,
    /// Olympus ORF (`IIRO`, `IIRS`, `MMOR`).
    Orf,
    /// Panasonic RW2 (`IIU\0`).
    Rw2,
    /// Fujifilm RAF (`FUJIFILMCCD-RAW `).
    Raf,
    /// Canon CR3 (ISO base media with brand `crx `).
    Cr3,
}

/// A byte range inside the file that should hold a complete JPEG stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewRange {
    /// Absolute offset of the first byte (expected `FF D8`).
    pub(crate) offset: u64,
    /// Length in bytes, at most [`MAX_PREVIEW_BYTES`].
    pub(crate) len: u64,
}

/// The first image of a TIFF file as IFD0 describes it, for decoding plain TIFFs directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TiffMainImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) samples_per_pixel: u32,
    pub(crate) bits_per_sample: u32,
    pub(crate) photometric: Option<u32>,
    pub(crate) compression: Option<u32>,
    /// PlanarConfiguration: 1 (or absent) stores samples together, 2 stores each in its own plane.
    pub(crate) planar_configuration: Option<u32>,
    /// True when IFD0 is stored in tiles: TileOffsets or TileByteCounts is present, which is
    /// what makes the TIFF decoder read tiles instead of strips.
    pub(crate) tiled: bool,
    pub(crate) tile_width: Option<u32>,
    pub(crate) tile_length: Option<u32>,
    pub(crate) rows_per_strip: Option<u32>,
    /// How many strip (or tile) offsets and byte counts IFD0 lists, when it lists them.
    pub(crate) chunk_offsets: Option<u32>,
    pub(crate) chunk_byte_counts: Option<u32>,
    /// The field among [`DECODER_SHORT_FIELDS`] with the most values, and that count.
    pub(crate) longest_short_field: (u16, u32),
}

/// Why IFD0's picture is not handed to the TIFF decoder at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TiffRefusal {
    /// A compression scheme outside [`DECODABLE_COMPRESSIONS`].
    Compression(u32),
    /// Planar tiles, which `tiff` 0.11.3 asserts on even when the file is valid.
    PlanarTiles,
    /// More samples per pixel than any picture format uses.
    TooManySamples(u32),
    /// Tiles missing a side, or far larger than the picture.
    TileSize { width: u32, length: u32 },
    /// More strip or tile entries than the picture's size implies.
    ChunkCount { listed: u32, expected: u64 },
    /// A field the decoder reads in full that holds far more values than it can need.
    FieldCount { tag: u16, values: u32 },
}

impl TiffRefusal {
    /// One phrase for an error message, completing "The picture ...".
    pub(crate) fn describe(self) -> String {
        match self {
            TiffRefusal::Compression(scheme) => {
                format!("uses compression scheme {scheme}, which this node does not decode")
            }
            TiffRefusal::PlanarTiles => {
                "stores each colour in its own plane of tiles, which this node does not decode"
                    .to_owned()
            }
            TiffRefusal::TooManySamples(n) => {
                format!("has {n} samples per pixel; pictures this node decodes have at most 5")
            }
            TiffRefusal::TileSize { width, length } => {
                format!("declares {width}x{length} tiles, which do not fit the picture's size")
            }
            TiffRefusal::ChunkCount { listed, expected } => {
                format!("lists {listed} strips or tiles where its size implies {expected}")
            }
            TiffRefusal::FieldCount { tag, values } => {
                format!("gives field {tag} {values} values, far more than a picture needs")
            }
        }
    }

    /// True when the file may be valid but uses something this node does not decode; false when
    /// its structure contradicts itself.
    pub(crate) fn is_unsupported_feature(self) -> bool {
        matches!(
            self,
            TiffRefusal::Compression(_) | TiffRefusal::PlanarTiles | TiffRefusal::TooManySamples(_)
        )
    }
}

impl TiffMainImage {
    /// Checks what IFD0 declares before any decoder sees it, so a layout the decoder handles
    /// badly, or a structure that would make it allocate or work far beyond the picture's size,
    /// is refused with a reason rather than decoded.
    pub(crate) fn layout_refusal(&self) -> Option<TiffRefusal> {
        let compression = self.compression.unwrap_or(1);
        if !DECODABLE_COMPRESSIONS.contains(&compression) {
            return Some(TiffRefusal::Compression(compression));
        }
        if self.planar_configuration == Some(2) && self.tiled {
            return Some(TiffRefusal::PlanarTiles);
        }
        if self.samples_per_pixel > MAX_SAMPLES_PER_PIXEL {
            return Some(TiffRefusal::TooManySamples(self.samples_per_pixel));
        }
        let (tag, values) = self.longest_short_field;
        if values > MAX_SHORT_FIELD_VALUES {
            return Some(TiffRefusal::FieldCount { tag, values });
        }
        let expected = match self.chunks_per_plane() {
            Ok(n) => n,
            Err(refusal) => return Some(refusal),
        };
        let planes = if self.planar_configuration == Some(2) {
            u64::from(self.samples_per_pixel.max(1))
        } else {
            1
        };
        let expected = expected.saturating_mul(planes);
        for listed in [self.chunk_offsets, self.chunk_byte_counts]
            .into_iter()
            .flatten()
        {
            if u64::from(listed) > expected {
                return Some(TiffRefusal::ChunkCount { listed, expected });
            }
        }
        None
    }

    /// Strips or tiles one plane of the picture needs, or the refusal for tiles that make no
    /// sense for its size.
    fn chunks_per_plane(&self) -> Result<u64, TiffRefusal> {
        let (width, height) = (u64::from(self.width), u64::from(self.height));
        if self.tiled {
            let (tw, tl) = (self.tile_width.unwrap_or(0), self.tile_length.unwrap_or(0));
            // In u64: a side near `u32::MAX` must not overflow when rounded up to whole tiles.
            let fits = |tile: u32, side: u32| {
                tile > 0
                    && u64::from(tile)
                        <= u64::from(side)
                            .next_multiple_of(16)
                            .max(u64::from(MAX_TILE_SIDE_BEYOND_PICTURE))
            };
            if !fits(tw, self.width) || !fits(tl, self.height) {
                return Err(TiffRefusal::TileSize {
                    width: tw,
                    length: tl,
                });
            }
            return Ok(width
                .div_ceil(u64::from(tw))
                .saturating_mul(height.div_ceil(u64::from(tl))));
        }
        let rows = self
            .rows_per_strip
            .filter(|r| *r > 0)
            .map_or(height, u64::from)
            .clamp(1, height.max(1));
        Ok(height.div_ceil(rows))
    }
}

/// What the locator found in one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawPreviews {
    /// Candidate JPEG ranges, deduplicated, in discovery order and not yet validated.
    pub(crate) previews: Vec<PreviewRange>,
    /// The container's orientation (TIFF IFD0 or CR3 `CMT1`), when it states one.
    pub(crate) orientation: Option<Orientation>,
    /// IFD0's image for TIFF layouts, when it declares one.
    pub(crate) main_image: Option<TiffMainImage>,
    /// True when the structure shows raw sensor data (DNG version, CFA or LinearRaw data, a CR2
    /// signature, or a vendor raw container), so previews should win over decoding IFD0.
    pub(crate) has_raw_markers: bool,
}

/// Decides the raw container family from the first bytes of a file.
pub(crate) fn sniff_raw_layout(prefix: &[u8]) -> Option<RawLayout> {
    let head = prefix.get(..4)?;
    match head {
        b"II*\0" | b"MM\0*" => Some(RawLayout::Tiff),
        b"IIRO" | b"IIRS" | b"MMOR" => Some(RawLayout::Orf),
        b"IIU\0" => Some(RawLayout::Rw2),
        _ if prefix.starts_with(b"FUJIFILMCCD-RAW ") => Some(RawLayout::Raf),
        _ if prefix.get(4..12) == Some(b"ftypcrx ") => Some(RawLayout::Cr3),
        _ => None,
    }
}

/// Locates the embedded previews of a raw file of `layout`, reading through `reader` only.
///
/// Returns an error only when the file itself cannot be read; structural problems leave the
/// result empty or partial, which the caller reports as "no usable embedded preview".
pub(crate) fn locate_raw_previews<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    layout: RawLayout,
) -> io::Result<RawPreviews> {
    let mut walker = Walker {
        io: BoundedIo::new(reader, file_len),
        visited: HashSet::new(),
        out: RawPreviews::default(),
    };
    match layout {
        RawLayout::Tiff | RawLayout::Orf | RawLayout::Rw2 => walker.walk_tiff_file(layout)?,
        RawLayout::Raf => walker.walk_raf()?,
        RawLayout::Cr3 => walker.walk_cr3()?,
    }
    if layout != RawLayout::Tiff {
        walker.out.has_raw_markers = true;
    }
    Ok(walker.out)
}

/// Positional reader that enforces the metadata byte and read-count budgets and the file length.
struct BoundedIo<'a, R> {
    inner: &'a mut R,
    file_len: u64,
    bytes_left: u64,
    reads_left: u32,
}

impl<'a, R: Read + Seek> BoundedIo<'a, R> {
    fn new(inner: &'a mut R, file_len: u64) -> Self {
        BoundedIo {
            inner,
            file_len,
            bytes_left: MAX_METADATA_READ_BYTES,
            reads_left: MAX_READS,
        }
    }

    /// Reads exactly `len` bytes at `offset`, or `Ok(None)` when the range lies outside the file
    /// or the budget is spent.
    fn read_at(&mut self, offset: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        let len64 = len as u64;
        let Some(end) = offset.checked_add(len64) else {
            return Ok(None);
        };
        if end > self.file_len || len64 > self.bytes_left || self.reads_left == 0 {
            return Ok(None);
        }
        self.bytes_left -= len64;
        self.reads_left -= 1;
        self.inner.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len];
        match self.inner.read_exact(&mut buf) {
            Ok(()) => Ok(Some(buf)),
            // The file shrank since it was opened; the caller's stamp check reports that.
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Reads up to `len` bytes at `offset`, clamped to the end of the file.
    fn read_up_to(&mut self, offset: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        let available = self.file_len.saturating_sub(offset);
        let clamped = usize::try_from(available.min(len as u64)).unwrap_or(0);
        if clamped == 0 {
            return Ok(None);
        }
        self.read_at(offset, clamped)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn from_marker(marker: &[u8]) -> Option<Endian> {
        match marker {
            b"II" => Some(Endian::Little),
            b"MM" => Some(Endian::Big),
            _ => None,
        }
    }

    fn u16(self, b: &[u8]) -> Option<u16> {
        let arr: [u8; 2] = b.get(..2)?.try_into().ok()?;
        Some(match self {
            Endian::Little => u16::from_le_bytes(arr),
            Endian::Big => u16::from_be_bytes(arr),
        })
    }

    fn u32(self, b: &[u8]) -> Option<u32> {
        let arr: [u8; 4] = b.get(..4)?.try_into().ok()?;
        Some(match self {
            Endian::Little => u32::from_le_bytes(arr),
            Endian::Big => u32::from_be_bytes(arr),
        })
    }
}

/// A TIFF structure whose offsets count from `base` with byte order `endian`.
#[derive(Clone, Copy, Debug)]
struct TiffView {
    base: u64,
    endian: Endian,
}

impl TiffView {
    fn abs(self, offset: u32) -> Option<u64> {
        self.base.checked_add(u64::from(offset))
    }
}

/// One 12-byte IFD entry.
#[derive(Clone, Copy, Debug)]
struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    value: [u8; 4],
}

impl Entry {
    /// The entry's raw 4-byte value field read as an offset or LONG.
    fn value_u32(&self, view: TiffView) -> Option<u32> {
        view.endian.u32(&self.value)
    }
}

/// The fields of one IFD that the locator acts on.
#[derive(Debug, Default)]
struct IfdFields {
    width: Option<u32>,
    height: Option<u32>,
    bits_per_sample: Option<u32>,
    samples_per_pixel: Option<u32>,
    compression: Option<u32>,
    photometric: Option<u32>,
    orientation: Option<u32>,
    new_subfile_type: Option<u32>,
    jpeg_if_offset: Option<u32>,
    jpeg_if_length: Option<u32>,
    strip_offsets: Option<Entry>,
    strip_byte_counts: Option<Entry>,
    planar_configuration: Option<u32>,
    rows_per_strip: Option<u32>,
    tile_width: Option<u32>,
    tile_length: Option<u32>,
    tile_offsets: Option<Entry>,
    tile_byte_counts: Option<Entry>,
    /// The field among [`DECODER_SHORT_FIELDS`] with the most values, and that count.
    longest_short_field: (u16, u32),
    sub_ifds: Option<Entry>,
    exif_ifd: Option<u32>,
    maker_note: Option<Entry>,
    dng_private_data: Option<Entry>,
    jpg_from_raw: Option<Entry>,
    dng_version: bool,
    cfa_pattern: bool,
    nikon_preview_ifd: Option<u32>,
    olympus_camera_settings: Option<u32>,
    olympus_thumbnail: Option<Entry>,
    olympus_preview_start: Option<u32>,
    olympus_preview_length: Option<u32>,
    pentax_preview_start: Option<u32>,
    pentax_preview_length: Option<u32>,
}

/// Which structure an IFD belongs to, deciding which vendor tags mean something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IfdRole {
    /// The first IFD of the main chain: orientation and the main image live here.
    Ifd0,
    /// A later IFD of the main chain, or a SubIFD.
    Image,
    /// The EXIF IFD, which may hold a maker note.
    Exif,
    /// Nikon's maker-note IFD.
    NikonMaker,
    /// Olympus's maker-note IFD.
    OlympusMaker,
    /// Olympus's CameraSettings sub-IFD.
    OlympusCameraSettings,
    /// Pentax's maker-note IFD.
    PentaxMaker,
}

struct Walker<'a, R> {
    io: BoundedIo<'a, R>,
    visited: HashSet<u64>,
    out: RawPreviews,
}

impl<R: Read + Seek> Walker<'_, R> {
    fn add_preview(&mut self, offset: u64, len: u64) {
        if self.out.previews.len() >= MAX_CANDIDATES
            || !(MIN_PREVIEW_BYTES..=MAX_PREVIEW_BYTES).contains(&len)
        {
            return;
        }
        let Some(end) = offset.checked_add(len) else {
            return;
        };
        if end > self.io.file_len {
            return;
        }
        let range = PreviewRange { offset, len };
        if !self.out.previews.contains(&range) {
            self.out.previews.push(range);
        }
    }

    fn walk_tiff_file(&mut self, layout: RawLayout) -> io::Result<()> {
        let Some(header) = self.io.read_at(0, 16)? else {
            return Ok(());
        };
        let Some(endian) = header.get(..2).and_then(Endian::from_marker) else {
            return Ok(());
        };
        let view = TiffView { base: 0, endian };
        let magic_ok = match (layout, endian.u16(&header[2..])) {
            (RawLayout::Tiff, Some(42)) => true,
            // ORF uses 0x4F52 ("RO") or 0x5352 ("RS"), RW2 uses 0x0055.
            (RawLayout::Orf, Some(0x4F52 | 0x5352)) => true,
            (RawLayout::Rw2, Some(0x0055)) => true,
            _ => false,
        };
        if !magic_ok {
            return Ok(());
        }
        // Canon CR2 marks its TIFF header with "CR" right after the IFD0 offset.
        if header.get(8..10) == Some(b"CR") {
            self.out.has_raw_markers = true;
        }
        let Some(ifd0) = endian.u32(&header[4..]) else {
            return Ok(());
        };
        self.walk_chain(view, ifd0)
    }

    /// Walks IFD0 and the IFDs linked after it.
    fn walk_chain(&mut self, view: TiffView, first: u32) -> io::Result<()> {
        let mut next = first;
        for link in 0..MAX_CHAIN_LINKS {
            if next == 0 {
                break;
            }
            let role = if link == 0 {
                IfdRole::Ifd0
            } else {
                IfdRole::Image
            };
            match self.walk_ifd(view, next, role)? {
                Some(following) => next = following,
                None => break,
            }
        }
        Ok(())
    }

    /// Reads one IFD, acts on its fields and follows its sub-structures. Returns the next-IFD
    /// offset, or `None` when the IFD was unreadable or already visited.
    fn walk_ifd(&mut self, view: TiffView, offset: u32, role: IfdRole) -> io::Result<Option<u32>> {
        let Some(abs) = view.abs(offset) else {
            return Ok(None);
        };
        if self.visited.len() >= MAX_IFDS || !self.visited.insert(abs) {
            return Ok(None);
        }
        let Some((entries, next)) = self.read_ifd_entries(view, abs)? else {
            return Ok(None);
        };
        let fields = self.collect_fields(view, &entries)?;
        self.act_on_fields(view, role, &fields)?;
        Ok(Some(next))
    }

    fn read_ifd_entries(
        &mut self,
        view: TiffView,
        abs: u64,
    ) -> io::Result<Option<(Vec<Entry>, u32)>> {
        let Some(count_bytes) = self.io.read_at(abs, 2)? else {
            return Ok(None);
        };
        let Some(count) = view.endian.u16(&count_bytes) else {
            return Ok(None);
        };
        let count = usize::from(count);
        if count == 0 || count > MAX_IFD_ENTRIES {
            return Ok(None);
        }
        let table_len = count * 12 + 4;
        let Some(table) = self.io.read_at(abs + 2, table_len)? else {
            return Ok(None);
        };
        let mut entries = Vec::with_capacity(count);
        for raw in table[..count * 12].as_chunks::<12>().0 {
            let (Some(tag), Some(typ), Some(cnt)) = (
                view.endian.u16(&raw[0..]),
                view.endian.u16(&raw[2..]),
                view.endian.u32(&raw[4..]),
            ) else {
                continue;
            };
            let mut value = [0u8; 4];
            value.copy_from_slice(&raw[8..12]);
            entries.push(Entry {
                tag,
                typ,
                count: cnt,
                value,
            });
        }
        let next = view.endian.u32(&table[count * 12..]).unwrap_or(0);
        Ok(Some((entries, next)))
    }

    /// Reads the first BYTE, SHORT or LONG value of `entry`.
    fn first_value(&mut self, view: TiffView, entry: &Entry) -> io::Result<Option<u32>> {
        Ok(self
            .values(view, entry, 1)?
            .and_then(|v| v.first().copied()))
    }

    /// Reads up to `max` BYTE, SHORT, LONG or IFD values of `entry`, inline or at its offset.
    ///
    /// The specification types fields like BitsPerSample as SHORT, but the `tiff` crate accepts
    /// any unsigned integer type, so the locator does too: a field it skipped would leave the
    /// memory estimate on a default the decoder does not use.
    fn values(
        &mut self,
        view: TiffView,
        entry: &Entry,
        max: usize,
    ) -> io::Result<Option<Vec<u32>>> {
        let unit = match entry.typ {
            1 => 1usize,
            3 => 2usize,
            4 | 13 => 4usize,
            _ => return Ok(None),
        };
        let count = usize::try_from(entry.count).unwrap_or(usize::MAX).min(max);
        if count == 0 {
            return Ok(None);
        }
        let total = entry.count as u64 * unit as u64;
        let bytes = if total <= 4 {
            entry.value.to_vec()
        } else {
            let Some(abs) = entry.value_u32(view).and_then(|o| view.abs(o)) else {
                return Ok(None);
            };
            match self.io.read_at(abs, count * unit)? {
                Some(bytes) => bytes,
                None => return Ok(None),
            }
        };
        let mut out = Vec::with_capacity(count);
        for chunk in bytes.chunks_exact(unit).take(count) {
            let v = match unit {
                1 => chunk.first().copied().map(u32::from),
                2 => view.endian.u16(chunk).map(u32::from),
                _ => view.endian.u32(chunk),
            };
            if let Some(v) = v {
                out.push(v);
            }
        }
        Ok(Some(out))
    }

    fn collect_fields(&mut self, view: TiffView, entries: &[Entry]) -> io::Result<IfdFields> {
        let mut f = IfdFields::default();
        for entry in entries {
            match entry.tag {
                TAG_IMAGE_WIDTH => f.width = self.first_value(view, entry)?,
                TAG_IMAGE_LENGTH => f.height = self.first_value(view, entry)?,
                TAG_BITS_PER_SAMPLE => f.bits_per_sample = self.first_value(view, entry)?,
                TAG_SAMPLES_PER_PIXEL => f.samples_per_pixel = self.first_value(view, entry)?,
                TAG_COMPRESSION => f.compression = self.first_value(view, entry)?,
                TAG_PHOTOMETRIC => f.photometric = self.first_value(view, entry)?,
                TAG_ORIENTATION => f.orientation = self.first_value(view, entry)?,
                TAG_NEW_SUBFILE_TYPE => f.new_subfile_type = self.first_value(view, entry)?,
                TAG_JPEG_IF_OFFSET => f.jpeg_if_offset = self.first_value(view, entry)?,
                TAG_JPEG_IF_LENGTH => f.jpeg_if_length = self.first_value(view, entry)?,
                TAG_STRIP_OFFSETS => f.strip_offsets = Some(*entry),
                TAG_STRIP_BYTE_COUNTS => f.strip_byte_counts = Some(*entry),
                TAG_PLANAR_CONFIGURATION => {
                    f.planar_configuration = self.first_value(view, entry)?;
                }
                TAG_ROWS_PER_STRIP => f.rows_per_strip = self.first_value(view, entry)?,
                TAG_TILE_WIDTH => f.tile_width = self.first_value(view, entry)?,
                TAG_TILE_LENGTH => f.tile_length = self.first_value(view, entry)?,
                TAG_TILE_OFFSETS => f.tile_offsets = Some(*entry),
                TAG_TILE_BYTE_COUNTS => f.tile_byte_counts = Some(*entry),
                TAG_SUB_IFDS => f.sub_ifds = Some(*entry),
                TAG_EXIF_IFD => f.exif_ifd = self.first_value(view, entry)?,
                TAG_MAKER_NOTE => f.maker_note = Some(*entry),
                TAG_DNG_PRIVATE_DATA => f.dng_private_data = Some(*entry),
                TAG_RW2_JPG_FROM_RAW => f.jpg_from_raw = Some(*entry),
                TAG_DNG_VERSION => f.dng_version = true,
                TAG_CFA_PATTERN => f.cfa_pattern = true,
                _ => {}
            }
            if DECODER_SHORT_FIELDS.contains(&entry.tag) && entry.count > f.longest_short_field.1 {
                f.longest_short_field = (entry.tag, entry.count);
            }
            // Vendor tags reuse small numbers, so their meaning depends on the IFD; record them
            // all and let `act_on_fields` read only the ones that belong to the IFD's role.
            match entry.tag {
                TAG_NIKON_PREVIEW_IFD => f.nikon_preview_ifd = self.first_value(view, entry)?,
                TAG_OLYMPUS_CAMERA_SETTINGS => {
                    // Written as IFD, LONG or UNDEFINED; in every case the value field holds the
                    // sub-IFD's offset.
                    f.olympus_camera_settings = entry.value_u32(view);
                }
                TAG_OLYMPUS_THUMBNAIL => f.olympus_thumbnail = Some(*entry),
                TAG_OLYMPUS_PREVIEW_START | TAG_OLYMPUS_PREVIEW_START_OLD => {
                    f.olympus_preview_start = self.first_value(view, entry)?;
                }
                TAG_OLYMPUS_PREVIEW_LENGTH | TAG_OLYMPUS_PREVIEW_LENGTH_OLD => {
                    f.olympus_preview_length = self.first_value(view, entry)?;
                }
                TAG_PENTAX_PREVIEW_START => {
                    f.pentax_preview_start = self.first_value(view, entry)?
                }
                TAG_PENTAX_PREVIEW_LENGTH => {
                    f.pentax_preview_length = self.first_value(view, entry)?;
                }
                _ => {}
            }
        }
        Ok(f)
    }

    fn act_on_fields(&mut self, view: TiffView, role: IfdRole, f: &IfdFields) -> io::Result<()> {
        match role {
            IfdRole::Ifd0 | IfdRole::Image | IfdRole::Exif => self.act_on_image_ifd(view, role, f),
            IfdRole::NikonMaker => {
                if let Some(off) = f.nikon_preview_ifd {
                    self.walk_ifd(view, off, IfdRole::Image)?;
                }
                Ok(())
            }
            IfdRole::OlympusMaker | IfdRole::OlympusCameraSettings => {
                if let (Some(start), Some(len)) =
                    (f.olympus_preview_start, f.olympus_preview_length)
                    && let Some(abs) = view.abs(start)
                {
                    self.add_preview(abs, u64::from(len));
                }
                if role == IfdRole::OlympusMaker {
                    if let Some(thumb) = f.olympus_thumbnail
                        && thumb.typ == 7
                        && let Some(abs) = thumb.value_u32(view).and_then(|o| view.abs(o))
                    {
                        self.add_preview(abs, u64::from(thumb.count));
                    }
                    if let Some(off) = f.olympus_camera_settings {
                        self.walk_ifd(view, off, IfdRole::OlympusCameraSettings)?;
                    }
                }
                Ok(())
            }
            IfdRole::PentaxMaker => {
                if let (Some(start), Some(len)) = (f.pentax_preview_start, f.pentax_preview_length)
                    && let Some(abs) = view.abs(start)
                {
                    self.add_preview(abs, u64::from(len));
                }
                Ok(())
            }
        }
    }

    fn act_on_image_ifd(&mut self, view: TiffView, role: IfdRole, f: &IfdFields) -> io::Result<()> {
        let is_sensor_data = matches!(
            f.photometric,
            Some(PHOTOMETRIC_CFA | PHOTOMETRIC_LINEAR_RAW)
        );
        if is_sensor_data || f.dng_version || f.cfa_pattern {
            self.out.has_raw_markers = true;
        }

        if role == IfdRole::Ifd0 {
            self.out.orientation = f
                .orientation
                .and_then(|o| u8::try_from(o).ok())
                .and_then(Orientation::from_exif);
            if let (Some(width), Some(height)) = (f.width, f.height) {
                // The decoder reads tiles when the tile offsets or byte counts are present, and
                // strips otherwise.
                let tiled = f.tile_offsets.is_some() || f.tile_byte_counts.is_some();
                let chunks = if tiled {
                    (f.tile_offsets, f.tile_byte_counts)
                } else {
                    (f.strip_offsets, f.strip_byte_counts)
                };
                self.out.main_image = Some(TiffMainImage {
                    width,
                    height,
                    samples_per_pixel: f.samples_per_pixel.unwrap_or(1),
                    bits_per_sample: f.bits_per_sample.unwrap_or(1),
                    photometric: f.photometric,
                    compression: f.compression,
                    planar_configuration: f.planar_configuration,
                    tiled,
                    tile_width: f.tile_width,
                    tile_length: f.tile_length,
                    rows_per_strip: f.rows_per_strip,
                    chunk_offsets: chunks.0.map(|e| e.count),
                    chunk_byte_counts: chunks.1.map(|e| e.count),
                    longest_short_field: f.longest_short_field,
                });
            }
        }

        // `JPEGInterchangeFormat` previews (ARW, NEF, CR2 IFD1, DNG thumbnails, EXIF IFD1).
        if let (Some(off), Some(len)) = (f.jpeg_if_offset, f.jpeg_if_length)
            && let Some(abs) = view.abs(off)
        {
            self.add_preview(abs, u64::from(len));
        }

        // Single-strip JPEG-compressed images that are pictures, not sensor data (CR2 IFD0, DNG
        // preview IFDs). Lossless-JPEG sensor strips that slip through are rejected later by
        // their SOF3 marker.
        if matches!(f.compression, Some(6 | 7))
            && !is_sensor_data
            && let (Some(offsets), Some(counts)) = (f.strip_offsets, f.strip_byte_counts)
            && offsets.count == 1
            && counts.count == 1
            && let (Some(off), Some(len)) = (
                self.first_value(view, &offsets)?,
                self.first_value(view, &counts)?,
            )
            && let Some(abs) = view.abs(off)
        {
            self.add_preview(abs, u64::from(len));
        }

        // Panasonic RW2: a complete JPEG (with its own EXIF) in IFD0.
        if let Some(entry) = f.jpg_from_raw
            && matches!(entry.typ, 1 | 7)
            && let Some(abs) = entry.value_u32(view).and_then(|o| view.abs(o))
        {
            self.add_preview(abs, u64::from(entry.count));
        }

        if let Some(subs) = f.sub_ifds {
            for off in self.values(view, &subs, MAX_SUB_IFDS)?.unwrap_or_default() {
                // A SubIFD may chain further IFDs; walk the first only, as cameras do not chain them.
                self.walk_ifd(view, off, IfdRole::Image)?;
            }
        }
        if let Some(off) = f.exif_ifd
            && role != IfdRole::Exif
        {
            self.walk_ifd(view, off, IfdRole::Exif)?;
        }
        if role == IfdRole::Exif
            && let Some(note) = f.maker_note
        {
            self.walk_maker_note(view, &note)?;
        }
        if role == IfdRole::Ifd0
            && let Some(private) = f.dng_private_data
            && private.typ == 1
        {
            // Only a Pentax-style note is recognised here; other DNGPrivateData (Adobe's relocated
            // `MakN` notes) needs offset rebasing and its previews are listed in SubIFDs anyway.
            self.walk_maker_note(view, &Entry { typ: 7, ..private })?;
        }
        Ok(())
    }

    /// Follows the Nikon, Olympus and Pentax maker notes, which hold mid-size previews that the
    /// standard IFDs do not list.
    fn walk_maker_note(&mut self, view: TiffView, note: &Entry) -> io::Result<()> {
        if note.typ != 7 || note.count < 16 {
            return Ok(());
        }
        let Some(start) = note.value_u32(view).and_then(|o| view.abs(o)) else {
            return Ok(());
        };
        let Some(head) = self.io.read_at(start, 18)? else {
            return Ok(());
        };
        if head.starts_with(b"Nikon\0") {
            // Type 3: "Nikon\0" + version (2) + padding (2), then a complete TIFF header whose
            // offsets count from its own start.
            let inner = start + 10;
            let Some(endian) = Endian::from_marker(&head[10..12]) else {
                return Ok(());
            };
            if endian.u16(&head[12..]) != Some(42) {
                return Ok(());
            }
            let Some(ifd) = endian.u32(&head[14..]) else {
                return Ok(());
            };
            self.walk_ifd(
                TiffView {
                    base: inner,
                    endian,
                },
                ifd,
                IfdRole::NikonMaker,
            )?;
        } else if head.starts_with(b"OLYMPUS\0") {
            // New style: "OLYMPUS\0" + byte order + version, IFD at +12, offsets count from the
            // start of the maker note.
            let Some(endian) = Endian::from_marker(&head[8..10]) else {
                return Ok(());
            };
            self.walk_ifd(
                TiffView {
                    base: start,
                    endian,
                },
                12,
                IfdRole::OlympusMaker,
            )?;
        } else if head.starts_with(b"OLYMP\0") {
            // Old style: IFD at +8, offsets count from the enclosing TIFF header.
            if let Some(off) = start
                .checked_sub(view.base)
                .and_then(|rel| u32::try_from(rel + 8).ok())
            {
                self.walk_ifd(view, off, IfdRole::OlympusMaker)?;
            }
        } else if head.starts_with(b"PENTAX \0") {
            // Newer Pentax (and the same note in Pentax DNGs' DNGPrivateData): "PENTAX \0" + byte
            // order, IFD at +10, offsets count from the start of the maker note.
            let Some(endian) = Endian::from_marker(&head[8..10]) else {
                return Ok(());
            };
            self.walk_ifd(
                TiffView {
                    base: start,
                    endian,
                },
                10,
                IfdRole::PentaxMaker,
            )?;
        } else if head.starts_with(b"AOC\0") {
            // Pentax: "AOC\0" + optional byte order, IFD at +6, offsets count from the enclosing
            // TIFF header.
            let endian = Endian::from_marker(&head[4..6]).unwrap_or(view.endian);
            if let Some(off) = start
                .checked_sub(view.base)
                .and_then(|rel| u32::try_from(rel + 6).ok())
            {
                self.walk_ifd(
                    TiffView {
                        base: view.base,
                        endian,
                    },
                    off,
                    IfdRole::PentaxMaker,
                )?;
            }
        }
        Ok(())
    }

    /// RAF: big-endian JPEG offset at byte 84 and length at byte 88 of the fixed header.
    fn walk_raf(&mut self) -> io::Result<()> {
        let Some(header) = self.io.read_at(0, 92)? else {
            return Ok(());
        };
        let (Some(off), Some(len)) = (
            Endian::Big.u32(&header[84..]),
            Endian::Big.u32(&header[88..]),
        ) else {
            return Ok(());
        };
        self.add_preview(u64::from(off), u64::from(len));
        Ok(())
    }

    /// CR3: walks the top-level boxes, Canon's metadata uuid inside `moov`, and the preview uuid.
    fn walk_cr3(&mut self) -> io::Result<()> {
        self.walk_boxes(0, self.io.file_len, Cr3Level::Top)
    }

    fn walk_boxes(&mut self, start: u64, end: u64, level: Cr3Level) -> io::Result<()> {
        let mut pos = start;
        for _ in 0..MAX_BOXES {
            if pos.checked_add(8).is_none_or(|p| p > end) {
                break;
            }
            let Some(head) = self.io.read_up_to(pos, 32)? else {
                break;
            };
            let Some(declared) = Endian::Big.u32(&head) else {
                break;
            };
            let Some(kind) = head.get(4..8).and_then(|b| <[u8; 4]>::try_from(b).ok()) else {
                break;
            };
            let (mut header_len, size) = match declared {
                0 => (8u64, end - pos),
                1 => {
                    let Some(large) = head
                        .get(8..16)
                        .and_then(|b| b.try_into().ok())
                        .map(u64::from_be_bytes)
                    else {
                        break;
                    };
                    (16u64, large)
                }
                n => (8u64, u64::from(n)),
            };
            if size < header_len {
                break;
            }
            let Some(box_end) = pos.checked_add(size).filter(|e| *e <= end) else {
                break;
            };
            let mut uuid = None;
            if &kind == b"uuid" {
                let hl = usize::try_from(header_len).unwrap_or(usize::MAX);
                uuid = head
                    .get(hl..hl + 16)
                    .and_then(|b| <[u8; 16]>::try_from(b).ok());
                header_len += 16;
            }
            // A `uuid` box's header can be longer than the size it declares.
            let Some(body) = pos.checked_add(header_len) else {
                break;
            };
            if body <= box_end {
                match (level, &kind, uuid) {
                    (Cr3Level::Top, b"moov", _) => {
                        self.walk_boxes(body, box_end, Cr3Level::Moov)?
                    }
                    (Cr3Level::Moov, b"uuid", Some(CR3_CANON_UUID)) => {
                        self.walk_boxes(body, box_end, Cr3Level::CanonMeta)?;
                    }
                    (Cr3Level::Top, b"uuid", Some(CR3_PREVIEW_UUID)) => {
                        // Eight bytes of version and flags precede the PRVW box.
                        if let Some(inner) = body.checked_add(8).filter(|b| *b <= box_end) {
                            self.walk_boxes(inner, box_end, Cr3Level::Preview)?;
                        }
                    }
                    (Cr3Level::CanonMeta, b"THMB", _) | (Cr3Level::Preview, b"PRVW", _) => {
                        self.add_jpeg_in_box(body, box_end)?;
                    }
                    (Cr3Level::CanonMeta, b"CMT1", _) => self.read_cmt1_orientation(body)?,
                    _ => {}
                }
            }
            pos = box_end;
            if declared == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Adds the JPEG inside a `THMB` or `PRVW` box: a short header (dimensions and size) precedes
    /// the stream, so the stream starts at the first `FF D8 FF` within the first 64 bytes.
    fn add_jpeg_in_box(&mut self, body: u64, box_end: u64) -> io::Result<()> {
        let Some(head) = self.io.read_up_to(body, 64)? else {
            return Ok(());
        };
        if let Some(offset) = head
            .windows(3)
            .position(|w| w == [0xFF, 0xD8, 0xFF])
            .and_then(|idx| body.checked_add(idx as u64))
        {
            self.add_preview(offset, box_end.saturating_sub(offset));
        }
        Ok(())
    }

    /// Reads the orientation from IFD0 of the TIFF structure in a CR3 `CMT1` box.
    fn read_cmt1_orientation(&mut self, body: u64) -> io::Result<()> {
        let Some(header) = self.io.read_at(body, 8)? else {
            return Ok(());
        };
        let Some(endian) = Endian::from_marker(&header[..2]) else {
            return Ok(());
        };
        if endian.u16(&header[2..]) != Some(42) {
            return Ok(());
        }
        let Some(ifd0) = endian.u32(&header[4..]) else {
            return Ok(());
        };
        let view = TiffView { base: body, endian };
        let Some(abs) = view.abs(ifd0) else {
            return Ok(());
        };
        if let Some((entries, _)) = self.read_ifd_entries(view, abs)?
            && let Some(entry) = entries.iter().find(|e| e.tag == TAG_ORIENTATION)
            && let Some(value) = self.first_value(view, entry)?
        {
            self.out.orientation = u8::try_from(value).ok().and_then(Orientation::from_exif);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cr3Level {
    Top,
    Moov,
    CanonMeta,
    Preview,
}

/// The SOF kind and size of a JPEG stream, read from its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JpegFrame {
    /// The SOF marker (0xC0 baseline, 0xC1 extended, 0xC2 progressive, 0xC3 lossless, ...).
    pub(crate) marker: u8,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl JpegFrame {
    /// True for the Huffman-coded DCT frames the decoder handles (baseline, extended sequential
    /// and progressive). Lossless (raw sensor strips), hierarchical and arithmetic-coded frames
    /// are refused.
    pub(crate) const fn is_decodable(&self) -> bool {
        matches!(self.marker, 0xC0..=0xC2) && self.width > 0 && self.height > 0
    }
}

/// Reads the first SOF marker of a JPEG stream from its header bytes, or `None` when `bytes` is
/// not a JPEG or no SOF appears before the first scan.
pub(crate) fn jpeg_frame(bytes: &[u8]) -> Option<JpegFrame> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut pos = 2usize;
    for _ in 0..1024 {
        while bytes.get(pos) == Some(&0xFF) && bytes.get(pos + 1) == Some(&0xFF) {
            pos += 1;
        }
        if bytes.get(pos) != Some(&0xFF) {
            return None;
        }
        let marker = *bytes.get(pos + 1)?;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([
            *bytes.get(pos + 2)?,
            *bytes.get(pos + 3)?,
        ]));
        if len < 2 {
            return None;
        }
        let is_sof = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if is_sof {
            let payload = bytes.get(pos + 4..pos + 2 + len)?;
            if payload.len() < 5 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
            let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
            return Some(JpegFrame {
                marker,
                width,
                height,
            });
        }
        pos = pos.checked_add(2 + len)?;
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::io::Cursor;

    use super::*;

    /// A tiny baseline JPEG header with an SOF0 of `w`x`h`, followed by filler bytes.
    fn fake_jpeg(w: u16, h: u16, sof: u8, total: usize) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, sof, 0x00, 0x11, 0x08];
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
        out.resize(total, 0x55);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    /// Little-endian TIFF builder: IFDs are laid out in order, each followed by its out-of-line
    /// values, and blobs are appended at the end.
    /// A "PENTAX \0" maker note with PreviewImageLength (0x0003) and PreviewImageStart (0x0004)
    /// relative to the note's own start.
    fn pentax_note(preview: &[u8]) -> Vec<u8> {
        let mut mn = b"PENTAX \0II".to_vec();
        mn.extend_from_slice(&2u16.to_le_bytes());
        let jpeg_rel: u32 = 10 + 2 + 2 * 12 + 4;
        for (tag, value) in [
            (TAG_PENTAX_PREVIEW_LENGTH, preview.len() as u32),
            (TAG_PENTAX_PREVIEW_START, jpeg_rel),
        ] {
            mn.extend_from_slice(&tag.to_le_bytes());
            mn.extend_from_slice(&4u16.to_le_bytes());
            mn.extend_from_slice(&1u32.to_le_bytes());
            mn.extend_from_slice(&value.to_le_bytes());
        }
        mn.extend_from_slice(&0u32.to_le_bytes());
        mn.extend_from_slice(preview);
        mn
    }

    #[test]
    fn follows_pentax_notes_in_exif_and_dng_private_data() {
        let preview = fake_jpeg(720, 480, 0xC0, 700);
        let note = pentax_note(&preview);
        let jpeg_rel = 10 + 2 + 2 * 12 + 4;

        // PEF: the note is the EXIF MakerNote.
        let mut t = TiffBuilder::new(42);
        let _ = t.ifd(&[(TAG_EXIF_IFD, 4, 1, 0)]);
        let exif = t.pos();
        t.ifd(&[(TAG_MAKER_NOTE, 7, note.len() as u32, 0)]);
        let note_at = t.blob(&note);
        let mut bytes = t.bytes;
        patch_entry(&mut bytes, 8, TAG_EXIF_IFD, exif);
        patch_entry(&mut bytes, exif, TAG_MAKER_NOTE, note_at);
        let found = locate(&bytes);
        assert_eq!(
            found.previews,
            vec![PreviewRange {
                offset: u64::from(note_at + jpeg_rel),
                len: preview.len() as u64
            }]
        );

        // Pentax DNG: the same note as IFD0's DNGPrivateData (BYTE).
        let mut d = TiffBuilder::new(42);
        let _ = d.ifd(&[
            (TAG_DNG_VERSION, 1, 4, 0x0001_0401),
            (TAG_DNG_PRIVATE_DATA, 1, note.len() as u32, 0),
        ]);
        let note_at = d.blob(&note);
        let mut bytes = d.bytes;
        patch_entry(&mut bytes, 8, TAG_DNG_PRIVATE_DATA, note_at);
        let found = locate(&bytes);
        assert!(found.has_raw_markers);
        assert_eq!(
            found.previews,
            vec![PreviewRange {
                offset: u64::from(note_at + jpeg_rel),
                len: preview.len() as u64
            }]
        );

        // Adobe's relocated notes are not followed (their offsets need rebasing).
        let mut adobe = b"Adobe\0MakN".to_vec();
        adobe.extend_from_slice(&note);
        let mut d = TiffBuilder::new(42);
        let _ = d.ifd(&[(TAG_DNG_PRIVATE_DATA, 1, adobe.len() as u32, 0)]);
        let at = d.blob(&adobe);
        let mut bytes = d.bytes;
        patch_entry(&mut bytes, 8, TAG_DNG_PRIVATE_DATA, at);
        assert!(locate(&bytes).previews.is_empty());
    }

    struct TiffBuilder {
        bytes: Vec<u8>,
    }

    impl TiffBuilder {
        fn new(magic: u16) -> Self {
            let mut bytes = b"II".to_vec();
            bytes.extend_from_slice(&magic.to_le_bytes());
            bytes.extend_from_slice(&8u32.to_le_bytes());
            TiffBuilder { bytes }
        }

        fn pos(&self) -> u32 {
            u32::try_from(self.bytes.len()).unwrap()
        }

        fn patch_u32(&mut self, at: u32, value: u32) {
            let at = at as usize;
            self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }

        /// Writes an IFD with `entries` (tag, type, count, value) and returns the position of its
        /// next-IFD field so the caller can link another IFD.
        fn ifd(&mut self, entries: &[(u16, u16, u32, u32)]) -> u32 {
            let mut sorted = entries.to_vec();
            sorted.sort_by_key(|e| e.0);
            self.bytes
                .extend_from_slice(&u16::try_from(sorted.len()).unwrap().to_le_bytes());
            for (tag, typ, count, value) in &sorted {
                self.bytes.extend_from_slice(&tag.to_le_bytes());
                self.bytes.extend_from_slice(&typ.to_le_bytes());
                self.bytes.extend_from_slice(&count.to_le_bytes());
                self.bytes.extend_from_slice(&value.to_le_bytes());
            }
            let next = self.pos();
            self.bytes.extend_from_slice(&0u32.to_le_bytes());
            next
        }

        fn blob(&mut self, data: &[u8]) -> u32 {
            let at = self.pos();
            self.bytes.extend_from_slice(data);
            at
        }
    }

    fn locate(bytes: &[u8]) -> RawPreviews {
        let layout = sniff_raw_layout(bytes).expect("known layout");
        locate_raw_previews(&mut Cursor::new(bytes), bytes.len() as u64, layout).unwrap()
    }

    /// IFD0's picture as the locator reads it from a single IFD with `entries`.
    fn main_of(entries: &[(u16, u16, u32, u32)]) -> TiffMainImage {
        let mut t = TiffBuilder::new(42);
        t.ifd(entries);
        locate(&t.bytes)
            .main_image
            .expect("IFD0 declares a picture")
    }

    const SIZE_64X48: [(u16, u16, u32, u32); 2] =
        [(TAG_IMAGE_WIDTH, 4, 1, 64), (TAG_IMAGE_LENGTH, 4, 1, 48)];

    /// What the layout check says about a 64x48 IFD0 with `extra` fields.
    fn refusal_of(extra: &[(u16, u16, u32, u32)]) -> Option<TiffRefusal> {
        let mut entries = SIZE_64X48.to_vec();
        entries.extend_from_slice(extra);
        main_of(&entries).layout_refusal()
    }

    /// TileWidth, TileLength, and `count` tile offsets and byte counts.
    fn tiles(width: u32, length: u32, count: u32) -> [(u16, u16, u32, u32); 4] {
        [
            (TAG_TILE_WIDTH, 4, 1, width),
            (TAG_TILE_LENGTH, 4, 1, length),
            (TAG_TILE_OFFSETS, 4, count, 8),
            (TAG_TILE_BYTE_COUNTS, 4, count, 8),
        ]
    }

    /// `count` strip offsets and byte counts.
    fn strips(count: u32) -> [(u16, u16, u32, u32); 2] {
        [
            (TAG_STRIP_OFFSETS, 4, count, 8),
            (TAG_STRIP_BYTE_COUNTS, 4, count, 8),
        ]
    }

    #[test]
    fn refuses_planar_tiles_but_not_planar_strips_or_chunky_tiles() {
        let planar = (TAG_PLANAR_CONFIGURATION, 3, 1, 2);
        let [tw, tl, to, tb] = tiles(16, 16, 12);
        assert_eq!(
            refusal_of(&[planar, tw, tl, to, tb]),
            Some(TiffRefusal::PlanarTiles)
        );
        // Either tile list alone makes the decoder take the tile path.
        assert_eq!(refusal_of(&[planar, to]), Some(TiffRefusal::PlanarTiles));
        assert_eq!(refusal_of(&[planar, tb]), Some(TiffRefusal::PlanarTiles));
        // Tile sizes next to strip lists are ignored by the decoder, which reads strips.
        let [so, sb] = strips(1);
        assert_eq!(refusal_of(&[planar, tw, tl, so, sb]), None);
        assert_eq!(
            refusal_of(&[(TAG_PLANAR_CONFIGURATION, 3, 1, 1), tw, tl, to, tb]),
            None
        );
        assert_eq!(refusal_of(&[tw, tl, to, tb]), None);
    }

    #[test]
    fn decodes_only_compression_schemes_the_decoder_is_trusted_with() {
        assert_eq!(refusal_of(&[]), None, "no Compression field means none");
        for scheme in [1, 5, 8, 32946, 32773] {
            assert_eq!(
                refusal_of(&[(TAG_COMPRESSION, 3, 1, scheme)]),
                None,
                "{scheme}"
            );
        }
        // JPEG (old and new), CCITT, JPEG 2000, lossy DNG and unknown schemes.
        for scheme in [6, 7, 2, 4, 34712, 34892, 99, 65535] {
            let refusal = refusal_of(&[(TAG_COMPRESSION, 3, 1, scheme)]);
            assert_eq!(refusal, Some(TiffRefusal::Compression(scheme)));
            assert!(refusal.unwrap().is_unsupported_feature());
        }
    }

    #[test]
    fn refuses_more_than_five_samples_per_pixel() {
        assert_eq!(refusal_of(&[(TAG_SAMPLES_PER_PIXEL, 3, 1, 5)]), None);
        for samples in [6, 10_000, 65535] {
            assert_eq!(
                refusal_of(&[(TAG_SAMPLES_PER_PIXEL, 3, 1, samples)]),
                Some(TiffRefusal::TooManySamples(samples))
            );
        }
    }

    #[test]
    fn refuses_decoder_fields_with_far_more_values_than_a_picture_needs() {
        let extra_samples = 0x0152;
        assert_eq!(refusal_of(&[(extra_samples, 3, 2, 8)]), None);
        assert_eq!(refusal_of(&[(extra_samples, 3, 16, 8)]), None);
        assert_eq!(
            refusal_of(&[(extra_samples, 3, 9997, 8)]),
            Some(TiffRefusal::FieldCount {
                tag: extra_samples,
                values: 9997
            })
        );
        // The longest field is the one named, whatever the order.
        assert_eq!(
            refusal_of(&[
                (TAG_PHOTOMETRIC, 3, 1_441_793, 8),
                (extra_samples, 3, 40, 8)
            ]),
            Some(TiffRefusal::FieldCount {
                tag: TAG_PHOTOMETRIC,
                values: 1_441_793
            })
        );
        // Fields the decoder does not read up front may be as long as they like.
        assert_eq!(refusal_of(&[(0x02BC, 1, 1 << 20, 8)]), None);
        let malformed = TiffRefusal::FieldCount { tag: 1, values: 2 };
        assert!(!malformed.is_unsupported_feature());
    }

    #[test]
    fn refuses_tiles_missing_a_side_or_far_beyond_the_picture() {
        // Padding a 64x48 picture out to one 1024x1024 tile is the most allowed.
        assert_eq!(refusal_of(&tiles(64, 48, 1)), None);
        assert_eq!(refusal_of(&tiles(1024, 1024, 1)), None);
        for (width, length) in [
            (1025, 16),
            (16, 1025),
            (65535, 16),
            (20_000_000, 1),
            (0, 16),
            (16, 0),
        ] {
            assert_eq!(
                refusal_of(&tiles(width, length, 1)),
                Some(TiffRefusal::TileSize { width, length }),
                "{width}x{length}"
            );
        }
        // Without TileWidth the decoder cannot read tiles either.
        let [_, tl, to, tb] = tiles(16, 16, 12);
        assert_eq!(
            refusal_of(&[tl, to, tb]),
            Some(TiffRefusal::TileSize {
                width: 0,
                length: 16
            })
        );
        // A big picture may use tiles bigger than 1024 as long as they stay within it.
        let main = main_of(&[
            (TAG_IMAGE_WIDTH, 4, 1, 8000),
            (TAG_IMAGE_LENGTH, 4, 1, 6000),
            (TAG_TILE_WIDTH, 4, 1, 4000),
            (TAG_TILE_LENGTH, 4, 1, 3008),
            (TAG_TILE_OFFSETS, 4, 4, 8),
        ]);
        assert_eq!(main.layout_refusal(), None);
        let malformed = TiffRefusal::TileSize {
            width: 0,
            length: 0,
        };
        assert!(!malformed.is_unsupported_feature());
    }

    #[test]
    fn a_picture_as_wide_as_the_field_allows_is_checked_without_overflow() {
        // Found by fuzzing: IFD0 claims a width of u32::MAX with 16x16 tiles, and rounding that
        // width up to whole tiles overflowed in u32. Fewer tiles than the size implies is not a
        // layout refusal; the size estimate refuses a picture this large before any decoder.
        let entries = [
            (TAG_IMAGE_WIDTH, 4, 1, u32::MAX),
            (TAG_IMAGE_LENGTH, 4, 1, 24),
            (TAG_TILE_WIDTH, 4, 1, 16),
            (TAG_TILE_LENGTH, 4, 1, 16),
            (TAG_TILE_OFFSETS, 4, 12, 8),
            (TAG_TILE_BYTE_COUNTS, 4, 12, 8),
        ];
        assert_eq!(main_of(&entries).layout_refusal(), None);
        let tall_tiles = [
            (TAG_IMAGE_WIDTH, 4, 1, u32::MAX),
            (TAG_IMAGE_LENGTH, 4, 1, 24),
            (TAG_TILE_WIDTH, 4, 1, 16),
            (TAG_TILE_LENGTH, 4, 1, 4096),
            (TAG_TILE_OFFSETS, 4, 12, 8),
            (TAG_TILE_BYTE_COUNTS, 4, 12, 8),
        ];
        assert_eq!(
            main_of(&tall_tiles).layout_refusal(),
            Some(TiffRefusal::TileSize {
                width: 16,
                length: 4096
            })
        );
    }

    #[test]
    fn refuses_more_strips_or_tiles_than_the_size_implies() {
        let rows = |n: u32| (TAG_ROWS_PER_STRIP, 4, 1, n);
        // One strip when RowsPerStrip is missing, zero, or larger than the picture.
        for extra in [vec![], vec![rows(0)], vec![rows(48)], vec![rows(u32::MAX)]] {
            let mut fields = extra.clone();
            fields.extend(strips(1));
            assert_eq!(refusal_of(&fields), None, "{extra:?}");
            fields.extend(strips(2));
            assert_eq!(
                refusal_of(&fields),
                Some(TiffRefusal::ChunkCount {
                    listed: 2,
                    expected: 1
                }),
                "{extra:?}"
            );
        }
        // 48 rows in strips of 5 is ten strips; fewer is the decoder's to reject.
        let [so, sb] = strips(10);
        assert_eq!(refusal_of(&[rows(5), so, sb]), None);
        assert_eq!(refusal_of(&[rows(5), so]), None);
        assert_eq!(refusal_of(&[rows(5), (TAG_STRIP_OFFSETS, 4, 3, 8)]), None);
        assert_eq!(
            refusal_of(&[rows(5), (TAG_STRIP_OFFSETS, 4, 8_000_000, 8)]),
            Some(TiffRefusal::ChunkCount {
                listed: 8_000_000,
                expected: 10
            })
        );
        assert_eq!(
            refusal_of(&[rows(5), so, (TAG_STRIP_BYTE_COUNTS, 4, 11, 8)]),
            Some(TiffRefusal::ChunkCount {
                listed: 11,
                expected: 10
            })
        );
        // Separate planes multiply the count: three planes of one strip each.
        let planar = (TAG_PLANAR_CONFIGURATION, 3, 1, 2);
        let rgb = (TAG_SAMPLES_PER_PIXEL, 3, 1, 3);
        let [so, sb] = strips(3);
        assert_eq!(refusal_of(&[planar, rgb, so, sb]), None);
        let [so, sb] = strips(4);
        assert_eq!(
            refusal_of(&[planar, rgb, so, sb]),
            Some(TiffRefusal::ChunkCount {
                listed: 4,
                expected: 3
            })
        );
        // 64x48 in 16x16 tiles is 4 by 3 tiles.
        assert_eq!(refusal_of(&tiles(16, 16, 12)), None);
        assert_eq!(
            refusal_of(&tiles(16, 16, 13)),
            Some(TiffRefusal::ChunkCount {
                listed: 13,
                expected: 12
            })
        );
        let malformed = TiffRefusal::ChunkCount {
            listed: 2,
            expected: 1,
        };
        assert!(!malformed.is_unsupported_feature());
    }

    #[test]
    fn reads_byte_typed_bits_and_samples_like_the_decoder() {
        // BitsPerSample as BYTE[3] = 16, 16, 16 inline, SamplesPerPixel as BYTE 3.
        let main = main_of(&[
            SIZE_64X48[0],
            SIZE_64X48[1],
            (
                TAG_BITS_PER_SAMPLE,
                1,
                3,
                u32::from_le_bytes([16, 16, 16, 0]),
            ),
            (TAG_SAMPLES_PER_PIXEL, 1, 1, 3),
        ]);
        assert_eq!((main.bits_per_sample, main.samples_per_pixel), (16, 3));
    }

    /// A reader of a file `u64::MAX` bytes long that holds `head` at its start, `tail` at its
    /// end, and zeros between.
    struct Ends {
        head: Vec<u8>,
        tail: Vec<u8>,
        pos: u64,
    }

    impl Read for Ends {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let tail_at = u64::MAX - self.tail.len() as u64;
            for (i, b) in buf.iter_mut().enumerate() {
                let at = self.pos.saturating_add(i as u64);
                *b = if at < self.head.len() as u64 {
                    self.head[at as usize]
                } else if at >= tail_at {
                    self.tail[(at - tail_at) as usize]
                } else {
                    0
                };
            }
            self.pos = self.pos.saturating_add(buf.len() as u64);
            Ok(buf.len())
        }
    }

    impl Seek for Ends {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            let SeekFrom::Start(at) = to else {
                return Err(io::Error::other("only absolute seeks"));
            };
            self.pos = at;
            Ok(at)
        }
    }

    #[test]
    fn cr3_boxes_at_the_end_of_the_largest_file_stop_cleanly() {
        // A 64-bit `free` box spanning all but the last 12 bytes, then a `uuid` box whose size
        // 0 ("to the end") leaves 12 bytes, less than its own 24-byte header.
        let mut head = vec![0, 0, 0, 1];
        head.extend_from_slice(b"free");
        head.extend_from_slice(&(u64::MAX - 12).to_be_bytes());
        let mut tail = vec![0, 0, 0, 0];
        tail.extend_from_slice(b"uuid");
        tail.extend_from_slice(&[0xAB; 4]);
        let mut file = Ends { head, tail, pos: 0 };
        let found = locate_raw_previews(&mut file, u64::MAX, RawLayout::Cr3).unwrap();
        assert!(found.previews.is_empty());
    }

    #[test]
    fn sniffs_every_layout_from_magic_bytes() {
        assert_eq!(sniff_raw_layout(b"II*\0\x08\0\0\0"), Some(RawLayout::Tiff));
        assert_eq!(sniff_raw_layout(b"MM\0*\0\0\0\x08"), Some(RawLayout::Tiff));
        assert_eq!(sniff_raw_layout(b"IIRO\x08\0\0\0"), Some(RawLayout::Orf));
        assert_eq!(sniff_raw_layout(b"MMOR\0\0\0\x08"), Some(RawLayout::Orf));
        assert_eq!(sniff_raw_layout(b"IIU\0\x08\0\0\0"), Some(RawLayout::Rw2));
        assert_eq!(
            sniff_raw_layout(b"FUJIFILMCCD-RAW 0201FF383501"),
            Some(RawLayout::Raf)
        );
        assert_eq!(
            sniff_raw_layout(b"\0\0\0\x18ftypcrx \0\0\0\x01"),
            Some(RawLayout::Cr3)
        );
        assert_eq!(sniff_raw_layout(b"\0\0\0\x18ftypheic"), None);
        assert_eq!(sniff_raw_layout(b"\xFF\xD8\xFF\xE0"), None);
        assert_eq!(sniff_raw_layout(b"II"), None);
    }

    #[test]
    fn finds_jpeg_interchange_and_strip_previews_with_orientation() {
        let small = fake_jpeg(160, 120, 0xC0, 400);
        let big = fake_jpeg(1616, 1080, 0xC0, 2000);
        let mut t = TiffBuilder::new(42);
        let ifd0_next = t.ifd(&[
            (TAG_ORIENTATION, 3, 1, 6),
            (TAG_IMAGE_WIDTH, 4, 1, 1616),
            (TAG_IMAGE_LENGTH, 4, 1, 1080),
            (TAG_COMPRESSION, 3, 1, 6),
            (TAG_JPEG_IF_OFFSET, 4, 1, 0),
            (TAG_JPEG_IF_LENGTH, 4, 1, big.len() as u32),
        ]);
        let ifd1 = t.pos();
        t.patch_u32(ifd0_next, ifd1);
        t.ifd(&[
            (TAG_COMPRESSION, 3, 1, 7),
            (TAG_PHOTOMETRIC, 3, 1, 6),
            (TAG_STRIP_OFFSETS, 4, 1, 0),
            (TAG_STRIP_BYTE_COUNTS, 4, 1, small.len() as u32),
        ]);
        let big_at = t.blob(&big);
        let small_at = t.blob(&small);
        // Patch the value fields now that the blob positions are known: entries are sorted by
        // tag, so find them by scanning.
        let mut bytes = t.bytes;
        patch_entry(&mut bytes, 8, TAG_JPEG_IF_OFFSET, big_at);
        patch_entry(&mut bytes, ifd1, TAG_STRIP_OFFSETS, small_at);

        let found = locate(&bytes);
        assert_eq!(found.orientation, Some(Orientation::Rotate90));
        assert_eq!(
            found.previews,
            vec![
                PreviewRange {
                    offset: u64::from(big_at),
                    len: big.len() as u64
                },
                PreviewRange {
                    offset: u64::from(small_at),
                    len: small.len() as u64
                },
            ]
        );
        assert!(!found.has_raw_markers);
        assert_eq!(
            found.main_image.map(|m| (m.width, m.height)),
            Some((1616, 1080))
        );
    }

    /// Rewrites the value field of `tag` in the IFD at `ifd`.
    fn patch_entry(bytes: &mut [u8], ifd: u32, tag: u16, value: u32) {
        let ifd = ifd as usize;
        let count = usize::from(u16::from_le_bytes([bytes[ifd], bytes[ifd + 1]]));
        for i in 0..count {
            let at = ifd + 2 + i * 12;
            if u16::from_le_bytes([bytes[at], bytes[at + 1]]) == tag {
                bytes[at + 8..at + 12].copy_from_slice(&value.to_le_bytes());
                return;
            }
        }
        panic!("tag {tag:#x} not in IFD at {ifd}");
    }

    #[test]
    fn skips_sensor_data_strips_and_flags_raw_markers() {
        let raw_strip = fake_jpeg(6000, 4000, 0xC3, 400);
        let mut t = TiffBuilder::new(42);
        t.ifd(&[
            (TAG_DNG_VERSION, 1, 4, 0x0000_0401),
            (TAG_SUB_IFDS, 4, 1, 0),
        ]);
        let sub = t.pos();
        t.ifd(&[
            (TAG_COMPRESSION, 3, 1, 7),
            (TAG_PHOTOMETRIC, 3, 1, PHOTOMETRIC_CFA),
            (TAG_STRIP_OFFSETS, 4, 1, 0),
            (TAG_STRIP_BYTE_COUNTS, 4, 1, raw_strip.len() as u32),
        ]);
        let at = t.blob(&raw_strip);
        let mut bytes = t.bytes;
        patch_entry(&mut bytes, 8, TAG_SUB_IFDS, sub);
        patch_entry(&mut bytes, sub, TAG_STRIP_OFFSETS, at);

        let found = locate(&bytes);
        assert!(found.has_raw_markers);
        assert!(found.previews.is_empty(), "{:?}", found.previews);
    }

    #[test]
    fn follows_nikon_and_olympus_maker_notes() {
        let preview = fake_jpeg(1620, 1080, 0xC0, 900);
        // Nikon type 3 maker note with an inner TIFF holding tag 0x0011 -> preview IFD.
        let mut note = b"Nikon\0\x02\x10\0\0".to_vec();
        let mut inner = TiffBuilder::new(42);
        let _ = inner.ifd(&[(TAG_NIKON_PREVIEW_IFD, 13, 1, 0)]);
        let preview_ifd = inner.pos();
        inner.ifd(&[
            (TAG_JPEG_IF_OFFSET, 4, 1, 0),
            (TAG_JPEG_IF_LENGTH, 4, 1, preview.len() as u32),
        ]);
        let jpeg_at = inner.blob(&preview);
        let mut inner_bytes = inner.bytes;
        patch_entry(&mut inner_bytes, 8, TAG_NIKON_PREVIEW_IFD, preview_ifd);
        patch_entry(&mut inner_bytes, preview_ifd, TAG_JPEG_IF_OFFSET, jpeg_at);
        note.extend_from_slice(&inner_bytes);

        let mut t = TiffBuilder::new(42);
        let _ = t.ifd(&[(TAG_EXIF_IFD, 4, 1, 0)]);
        let exif = t.pos();
        t.ifd(&[(TAG_MAKER_NOTE, 7, note.len() as u32, 0)]);
        let note_at = t.blob(&note);
        let mut bytes = t.bytes;
        patch_entry(&mut bytes, 8, TAG_EXIF_IFD, exif);
        patch_entry(&mut bytes, exif, TAG_MAKER_NOTE, note_at);

        let found = locate(&bytes);
        assert_eq!(
            found.previews,
            vec![PreviewRange {
                offset: u64::from(note_at + 10 + jpeg_at),
                len: preview.len() as u64
            }]
        );

        // Olympus new-style maker note: CameraSettings sub-IFD with PreviewImageStart/Length
        // relative to the maker note.
        let mut ol = TiffBuilder::new(0x4F52);
        let _ = ol.ifd(&[(TAG_EXIF_IFD, 4, 1, 0)]);
        let exif = ol.pos();
        ol.ifd(&[(TAG_MAKER_NOTE, 7, 0, 0)]);
        let note_at = ol.pos();
        let mut mn = b"OLYMPUS\0II\x03\0".to_vec();
        // Maker-note IFD at +12 with CameraSettings (type IFD) pointing at +12+2+12+4 = 30.
        mn.extend_from_slice(&1u16.to_le_bytes());
        mn.extend_from_slice(&TAG_OLYMPUS_CAMERA_SETTINGS.to_le_bytes());
        mn.extend_from_slice(&13u16.to_le_bytes());
        mn.extend_from_slice(&1u32.to_le_bytes());
        mn.extend_from_slice(&30u32.to_le_bytes());
        mn.extend_from_slice(&0u32.to_le_bytes());
        let jpeg_rel = 30 + 2 + 2 * 12 + 4;
        mn.extend_from_slice(&2u16.to_le_bytes());
        for (tag, value) in [
            (TAG_OLYMPUS_PREVIEW_START, jpeg_rel),
            (TAG_OLYMPUS_PREVIEW_LENGTH, preview.len() as u32),
        ] {
            mn.extend_from_slice(&tag.to_le_bytes());
            mn.extend_from_slice(&4u16.to_le_bytes());
            mn.extend_from_slice(&1u32.to_le_bytes());
            mn.extend_from_slice(&value.to_le_bytes());
        }
        mn.extend_from_slice(&0u32.to_le_bytes());
        mn.extend_from_slice(&preview);
        ol.blob(&mn);
        let mut bytes = ol.bytes;
        patch_entry(&mut bytes, 8, TAG_EXIF_IFD, exif);
        // Fix the maker note's count and offset.
        let ifd = exif as usize;
        bytes[ifd + 2 + 4..ifd + 2 + 8].copy_from_slice(&(mn.len() as u32).to_le_bytes());
        patch_entry(&mut bytes, exif, TAG_MAKER_NOTE, note_at);

        let found = locate(&bytes);
        assert!(found.has_raw_markers);
        assert_eq!(
            found.previews,
            vec![PreviewRange {
                offset: u64::from(note_at + jpeg_rel),
                len: preview.len() as u64
            }]
        );
    }

    #[test]
    fn finds_rw2_jpg_from_raw() {
        let preview = fake_jpeg(1920, 1440, 0xC0, 700);
        let mut t = TiffBuilder::new(0x55);
        t.ifd(&[(TAG_RW2_JPG_FROM_RAW, 7, preview.len() as u32, 0)]);
        let at = t.blob(&preview);
        let mut bytes = t.bytes;
        patch_entry(&mut bytes, 8, TAG_RW2_JPG_FROM_RAW, at);
        let found = locate(&bytes);
        assert!(found.has_raw_markers);
        assert_eq!(found.previews.len(), 1);
        assert_eq!(found.previews[0].offset, u64::from(at));
    }

    #[test]
    fn finds_raf_header_preview() {
        let preview = fake_jpeg(4416, 2944, 0xC0, 600);
        let mut bytes = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        bytes.resize(100, 0);
        bytes[84..88].copy_from_slice(&100u32.to_be_bytes());
        bytes[88..92].copy_from_slice(&(preview.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&preview);
        let found = locate(&bytes);
        assert_eq!(
            found.previews,
            vec![PreviewRange {
                offset: 100,
                len: preview.len() as u64
            }]
        );
        assert_eq!(found.orientation, None);
    }

    fn bmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(8 + body.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn uuid_box(uuid: &[u8; 16], body: &[u8]) -> Vec<u8> {
        let mut inner = uuid.to_vec();
        inner.extend_from_slice(body);
        bmff_box(b"uuid", &inner)
    }

    #[test]
    fn finds_cr3_thmb_prvw_and_cmt1_orientation() {
        let thumb = fake_jpeg(160, 120, 0xC0, 300);
        let prvw = fake_jpeg(1620, 1080, 0xC0, 800);
        let mut cmt1 = TiffBuilder::new(42);
        cmt1.ifd(&[(TAG_ORIENTATION, 3, 1, 8)]);
        let mut thmb_body = vec![0u8; 16];
        thmb_body.extend_from_slice(&thumb);
        let mut canon = bmff_box(b"CMT1", &cmt1.bytes);
        canon.extend_from_slice(&bmff_box(b"THMB", &thmb_body));
        let moov = bmff_box(b"moov", &uuid_box(&CR3_CANON_UUID, &canon));
        let mut prvw_body = vec![0u8; 16];
        prvw_body.extend_from_slice(&prvw);
        let mut preview_body = vec![0u8; 8];
        preview_body.extend_from_slice(&bmff_box(b"PRVW", &prvw_body));

        let mut file = bmff_box(b"ftyp", b"crx \0\0\0\x01crx isom");
        let moov_at = file.len();
        file.extend_from_slice(&moov);
        let preview_at = file.len();
        file.extend_from_slice(&uuid_box(&CR3_PREVIEW_UUID, &preview_body));
        file.extend_from_slice(&bmff_box(b"mdat", &[0u8; 64]));

        let found = locate(&file);
        assert_eq!(found.orientation, Some(Orientation::Rotate270));
        assert_eq!(found.previews.len(), 2);
        let thmb_start = moov_at + 8 + 8 + 16 + 8 + cmt1.bytes.len() + 8 + 16;
        assert_eq!(found.previews[0].offset, thmb_start as u64);
        let prvw_start = preview_at + 8 + 16 + 8 + 8 + 16;
        assert_eq!(found.previews[1].offset, prvw_start as u64);
        assert_eq!(found.previews[1].len, prvw.len() as u64);
    }

    #[test]
    fn hostile_structures_end_without_panics_or_runaway_reads() {
        // IFD that points at itself as its next IFD and as its own SubIFD.
        let mut t = TiffBuilder::new(42);
        let next = t.ifd(&[(TAG_SUB_IFDS, 4, 1, 8), (TAG_EXIF_IFD, 4, 1, 8)]);
        t.patch_u32(next, 8);
        let found = locate(&t.bytes);
        assert!(found.previews.is_empty());

        // Entry count far beyond the file, offsets past EOF, and a preview length past EOF.
        let mut bad = b"II*\0\x08\0\0\0\xFF\xFF".to_vec();
        bad.resize(64, 0xEE);
        assert!(locate(&bad).previews.is_empty());
        let mut t = TiffBuilder::new(42);
        t.ifd(&[
            (TAG_JPEG_IF_OFFSET, 4, 1, 16),
            (TAG_JPEG_IF_LENGTH, 4, 1, u32::MAX),
            (TAG_SUB_IFDS, 4, 1_000_000, 0xFFFF_FFF0),
        ]);
        assert!(locate(&t.bytes).previews.is_empty());

        // CR3 with a zero-size box loop and a box larger than the file.
        let mut cr3 = bmff_box(b"ftyp", b"crx \0\0\0\x01");
        cr3.extend_from_slice(&[0, 0, 0, 8, b'f', b'r', b'e', b'e']);
        cr3.extend_from_slice(&[0x7F, 0xFF, 0xFF, 0xFF, b'm', b'o', b'o', b'v']);
        assert!(locate(&cr3).previews.is_empty());

        // Truncated headers for every layout.
        for prefix in [
            &b"II*\0"[..],
            &b"IIRO\x08"[..],
            &b"IIU\0"[..],
            &b"FUJIFILMCCD-RAW "[..],
            &b"\0\0\0\x10ftypcrx "[..],
        ] {
            let layout = sniff_raw_layout(prefix).unwrap();
            let found =
                locate_raw_previews(&mut Cursor::new(prefix), prefix.len() as u64, layout).unwrap();
            assert!(found.previews.is_empty());
        }
    }

    #[test]
    fn jpeg_frame_reports_sof_kind_and_size() {
        let baseline = jpeg_frame(&fake_jpeg(320, 240, 0xC0, 64)).unwrap();
        assert_eq!((baseline.width, baseline.height), (320, 240));
        assert!(baseline.is_decodable());
        assert!(
            jpeg_frame(&fake_jpeg(320, 240, 0xC2, 64))
                .unwrap()
                .is_decodable()
        );
        assert!(
            !jpeg_frame(&fake_jpeg(320, 240, 0xC3, 64))
                .unwrap()
                .is_decodable()
        );
        assert!(
            !jpeg_frame(&fake_jpeg(0, 240, 0xC0, 64))
                .unwrap()
                .is_decodable()
        );
        assert_eq!(jpeg_frame(b"\x89PNG\r\n"), None);
        assert_eq!(jpeg_frame(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00]), None);
    }
}
