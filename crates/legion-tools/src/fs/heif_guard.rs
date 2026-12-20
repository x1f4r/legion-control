//! Structural limits for HEIF files, checked before `heic-rs` parses them.
//!
//! `heic-rs` 0.1.5 bounds most of what a file declares by the bytes that hold it, but three
//! structures still cost far more than their size:
//!
//! - `ipma` entries for the same item are merged by a linear search, so n entries cost n²/2
//!   comparisons: 150,000 entries in a 750 KB file kept a release build busy for 2.8 seconds.
//! - `iloc` field sizes may all be zero, so an extent takes no bytes, yet every declared extent is
//!   reserved: 579 bytes asked for 120 MiB.
//! - The HEVC parameter sets, not the container's `ispe`, size the decoder's picture buffers, and
//!   `heic-rs` checks only the size left after the conformance window crops it.
//!
//! [`check_structure`] refuses the first two from counts alone, before anything is parsed.
//! [`coded_size`] reads the size the decoder will allocate, so the caller can hold it to its plan.
//! The module uses nothing else from this crate, so a fuzzer can include it on its own.

/// Largest `meta` box accepted (256 KiB). The largest measured in files from `heif-enc` was
/// 10 KiB, for a 192-tile 8064x6048 grid; a 48-tile grid with EXIF and ICC was 5.5 KiB, and one
/// with an alpha grid 6.2 KiB.
pub(crate) const MAX_META_BYTES: u64 = 256 * 1024;
/// Most items, item locations, property-association entries or item references a file may list
/// (4096). A 192-tile grid lists about 200 of each.
pub(crate) const MAX_ENTRIES: u64 = 4096;
/// Most extents across every item location (16384).
pub(crate) const MAX_EXTENTS: u64 = 16384;

/// What a [`HeifRefusal::TooMany`] counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entries {
    Items,
    Locations,
    Associations,
    References,
    Extents,
}

impl Entries {
    fn name(self) -> &'static str {
        match self {
            Entries::Items => "items",
            Entries::Locations => "item locations",
            Entries::Associations => "property associations",
            Entries::References => "item references",
            Entries::Extents => "item extents",
        }
    }
}

/// Why a file is refused before `heic-rs` parses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeifRefusal {
    /// A `meta` box larger than [`MAX_META_BYTES`].
    MetaSize(u64),
    /// More entries of one kind than [`MAX_ENTRIES`] (or [`MAX_EXTENTS`]) allows.
    TooMany { what: Entries, count: u64 },
    /// An item split into several extents whose fields all take zero bytes.
    ZeroWidthExtents { extents: u16 },
}

impl HeifRefusal {
    /// One phrase completing "the picture ...".
    pub(crate) fn describe(self) -> String {
        match self {
            HeifRefusal::MetaSize(size) => format!(
                "has a {size}-byte item catalogue; this node reads at most {MAX_META_BYTES} bytes"
            ),
            HeifRefusal::TooMany { what, count } => {
                format!(
                    "lists {count} {}, far more than a picture needs",
                    what.name()
                )
            }
            HeifRefusal::ZeroWidthExtents { extents } => {
                format!("splits an item into {extents} pieces that take no space")
            }
        }
    }
}

/// Checks the counts in the file's `meta` box against the limits above.
///
/// Only declared counts and sizes are read. Anything malformed is left for `heic-rs` to refuse
/// in its own words, so this never rejects a file the decoder would read within the limits.
pub(crate) fn check_structure(file: &[u8]) -> Result<(), HeifRefusal> {
    // `heic-rs` reads the first top-level `meta` box.
    let Some(meta) = boxes(file).find(|b| &b.kind == b"meta") else {
        return Ok(());
    };
    if meta.size > MAX_META_BYTES {
        return Err(HeifRefusal::MetaSize(meta.size));
    }
    let mut associations = 0;
    let mut references = 0;
    // `meta` is a full box: four bytes of version and flags come first.
    for child in boxes(meta.payload.get(4..).unwrap_or_default()) {
        match &child.kind {
            b"iinf" => check_iinf(child.payload)?,
            b"iloc" => check_iloc(child.payload)?,
            b"iprp" => {
                for p in boxes(child.payload).filter(|p| &p.kind == b"ipma") {
                    associations += ipma_entries(p.payload);
                    limit(Entries::Associations, associations, MAX_ENTRIES)?;
                }
            }
            b"iref" => {
                references += iref_references(child.payload);
                limit(Entries::References, references, MAX_ENTRIES)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn limit(what: Entries, count: u64, max: u64) -> Result<(), HeifRefusal> {
    if count > max {
        return Err(HeifRefusal::TooMany { what, count });
    }
    Ok(())
}

/// `iinf`: a u16 entry count in version 0, u32 after.
fn check_iinf(payload: &[u8]) -> Result<(), HeifRefusal> {
    let mut r = Reader::new(payload);
    let Some(version) = r.full_box() else {
        return Ok(());
    };
    let count = if version == 0 {
        r.u16().map(u64::from)
    } else {
        r.u32().map(u64::from)
    };
    limit(Entries::Items, count.unwrap_or(0), MAX_ENTRIES)
}

/// `iloc`: walks every item's header and skips its extents by their declared field sizes.
fn check_iloc(payload: &[u8]) -> Result<(), HeifRefusal> {
    let mut r = Reader::new(payload);
    let Some(version) = r.full_box().filter(|v| *v <= 2) else {
        return Ok(());
    };
    let (Some(sizes), Some(sizes2)) = (r.u8(), r.u8()) else {
        return Ok(());
    };
    let (offset_size, length_size) = (usize::from(sizes >> 4), usize::from(sizes & 0x0f));
    let base_offset_size = usize::from(sizes2 >> 4);
    let index_size = if version >= 1 {
        usize::from(sizes2 & 0x0f)
    } else {
        0
    };
    let extent_bytes = offset_size + length_size + index_size;
    let items = if version < 2 {
        r.u16().map(u64::from)
    } else {
        r.u32().map(u64::from)
    };
    let Some(items) = items else {
        return Ok(());
    };
    limit(Entries::Locations, items, MAX_ENTRIES)?;
    let id_bytes = if version < 2 { 2 } else { 4 };
    let construction_bytes = if version >= 1 { 2 } else { 0 };
    let mut extents = 0u64;
    for _ in 0..items {
        // Item id, construction method, data reference index and base offset.
        if r.skip(id_bytes + construction_bytes + 2 + base_offset_size)
            .is_none()
        {
            return Ok(());
        }
        let Some(count) = r.u16() else {
            return Ok(());
        };
        if extent_bytes == 0 && count > 1 {
            return Err(HeifRefusal::ZeroWidthExtents { extents: count });
        }
        extents += u64::from(count);
        limit(Entries::Extents, extents, MAX_EXTENTS)?;
        if r.skip(usize::from(count) * extent_bytes).is_none() {
            return Ok(());
        }
    }
    Ok(())
}

/// `ipma`: its u32 entry count.
fn ipma_entries(payload: &[u8]) -> u64 {
    let mut r = Reader::new(payload);
    r.full_box().and_then(|_| r.u32()).map_or(0, u64::from)
}

/// `iref`: one per reference box plus the references each lists.
fn iref_references(payload: &[u8]) -> u64 {
    let mut r = Reader::new(payload);
    let Some(version) = r.full_box() else {
        return 0;
    };
    let id_bytes = if version == 0 { 2 } else { 4 };
    boxes(r.rest())
        .map(|b| {
            let mut br = Reader::new(b.payload);
            let count = br.skip(id_bytes).and_then(|()| br.u16()).unwrap_or(0);
            1 + u64::from(count)
        })
        .sum()
}

/// The coded luma size, before any cropping, that `parameter_sets` make the decoder allocate:
/// the widest and tallest of their sequence parameter sets.
///
/// `parameter_sets` are NAL units with their two-byte headers, as `hvcC` stores them. `None` when
/// no SPS can be read as far as its size, which the decoder then refuses on its own.
pub(crate) fn coded_size(parameter_sets: &[&[u8]]) -> Option<(u32, u32)> {
    parameter_sets
        .iter()
        .filter(|nal| nal.first().is_some_and(|b| (b >> 1) & 0x3f == NAL_SPS))
        .filter_map(|nal| sps_coded_size(nal))
        .reduce(|(w, h), (w2, h2)| (w.max(w2), h.max(h2)))
}

/// NAL unit type of a sequence parameter set.
const NAL_SPS: u8 = 33;
/// The SPS fields up to the picture size fit in 106 bytes, even with seven sub-layers.
const SPS_PREFIX_BYTES: usize = 160;

/// Reads `pic_width_in_luma_samples` and `pic_height_in_luma_samples` (H.265 7.3.2.2).
fn sps_coded_size(nal: &[u8]) -> Option<(u32, u32)> {
    let mut rbsp = [0u8; SPS_PREFIX_BYTES];
    let len = unescape(nal.get(2..)?, &mut rbsp);
    let mut r = Bits::new(rbsp.get(..len)?);
    r.skip(4)?; // sps_video_parameter_set_id
    let sub_layers = r.u(3)? as usize; // sps_max_sub_layers_minus1
    r.skip(1)?; // sps_temporal_id_nesting_flag
    // profile_tier_level(1, sps_max_sub_layers_minus1): 88 bits of general profile, 8 of level.
    r.skip(96)?;
    let mut present = [(false, false); 7];
    for flags in present.iter_mut().take(sub_layers) {
        *flags = (r.u(1)? == 1, r.u(1)? == 1);
    }
    if sub_layers > 0 {
        r.skip(2 * (8 - sub_layers))?; // reserved_zero_2bits
    }
    for (profile, level) in present.iter().take(sub_layers) {
        r.skip(if *profile { 88 } else { 0 } + if *level { 8 } else { 0 })?;
    }
    r.ue()?; // sps_seq_parameter_set_id
    if r.ue()? == 3 {
        r.skip(1)?; // separate_colour_plane_flag
    }
    Some((r.ue()?, r.ue()?))
}

/// Copies `nal` into `out` without its emulation-prevention bytes (a `03` after two zero bytes),
/// stopping when `out` is full. Returns the bytes written.
fn unescape(nal: &[u8], out: &mut [u8]) -> usize {
    let (mut len, mut zeros) = (0, 0);
    for &b in nal {
        if len == out.len() {
            break;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out[len] = b;
        len += 1;
    }
    len
}

/// One ISO base media box: its type, the size it declares, and as much of its payload as `data`
/// holds.
struct BoxRef<'a> {
    kind: [u8; 4],
    size: u64,
    payload: &'a [u8],
}

/// The boxes in `data`, in order, ending at the first header that is cut short or contradicts
/// itself.
fn boxes(data: &[u8]) -> impl Iterator<Item = BoxRef<'_>> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let mut r = Reader::new(rest);
        let size32 = r.u32()?;
        let kind: [u8; 4] = r.take(4)?.try_into().ok()?;
        let size = match size32 {
            0 => rest.len() as u64,
            1 => r.u64()?,
            n => u64::from(n),
        };
        if kind == *b"uuid" {
            r.skip(16)?;
        }
        let header = (rest.len() - r.rest().len()) as u64;
        if size < header {
            return None;
        }
        let body = usize::try_from(size - header).unwrap_or(usize::MAX);
        let payload = r.rest().get(..body).unwrap_or(r.rest());
        rest = r.rest().get(body..).unwrap_or_default();
        Some(BoxRef {
            kind,
            size,
            payload,
        })
    })
}

/// Big-endian reads from a byte slice; every read is `None` past the end.
struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.data.split_at_checked(n)?;
        self.data = rest;
        Some(head)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.take(n).map(|_| ())
    }

    fn rest(&self) -> &'a [u8] {
        self.data
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2)?.try_into().ok().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_be_bytes)
    }

    /// A full box's version, skipping its three flag bytes.
    fn full_box(&mut self) -> Option<u8> {
        let version = self.u8()?;
        self.skip(3)?;
        Some(version)
    }
}

/// Most-significant-bit-first reads from a byte slice.
struct Bits<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.bit.checked_add(n)?;
        if end > self.data.len() * 8 {
            return None;
        }
        self.bit = end;
        Some(())
    }

    /// `n` bits (at most 32) as an unsigned number.
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = self.data.get(self.bit / 8)?;
            v = (v << 1) | u64::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        u32::try_from(v).ok()
    }

    /// An unsigned Exp-Golomb number, `ue(v)`; `None` above 2^32 - 2.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = u64::from(self.u(zeros)?);
        u32::try_from((1u64 << zeros) - 1 + rest).ok()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn bmff(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(body.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        let mut b = vec![version, 0, 0, 0];
        b.extend_from_slice(body);
        bmff(kind, &b)
    }

    /// `ftyp` and a `meta` box holding `children`.
    fn heif(children: &[Vec<u8>]) -> Vec<u8> {
        let mut file = bmff(b"ftyp", b"heic\0\0\0\0mif1heic");
        file.extend(full(b"meta", 0, &children.concat()));
        file
    }

    /// An `iloc` (version 1) of `items` items, each with `extents` extents of `sizes` bytes per
    /// offset and length.
    fn iloc(items: u16, extents: u16, sizes: u8) -> Vec<u8> {
        let mut body = vec![(sizes << 4) | sizes, 0];
        body.extend_from_slice(&items.to_be_bytes());
        for id in 1..=items {
            body.extend_from_slice(&id.to_be_bytes());
            body.extend_from_slice(&[0, 0, 0, 0]); // construction method, data reference
            body.extend_from_slice(&extents.to_be_bytes());
            body.resize(
                body.len() + usize::from(extents) * usize::from(sizes) * 2,
                0,
            );
        }
        full(b"iloc", 1, &body)
    }

    const FIXTURES: [&[u8]; 5] = [
        include_bytes!("../../tests/fixtures/pictures/alpha.heic"),
        include_bytes!("../../tests/fixtures/pictures/quadrants-grid-thumb.heic"),
        include_bytes!("../../tests/fixtures/pictures/quadrants-10bit-444.heic"),
        include_bytes!("../../tests/fixtures/pictures/quadrants-mirror.heic"),
        include_bytes!("../../tests/fixtures/pictures/quadrants-rotate90.heic"),
    ];

    #[test]
    fn real_files_pass() {
        for file in FIXTURES {
            assert_eq!(check_structure(file), Ok(()));
        }
        assert_eq!(check_structure(b""), Ok(()));
        assert_eq!(check_structure(&[0xFF; 64]), Ok(()));
    }

    #[test]
    fn refuses_a_meta_box_over_the_limit() {
        let free = |n: usize| bmff(b"free", &vec![0; n]);
        let at_limit = heif(&[free(MAX_META_BYTES as usize - 20)]);
        assert_eq!(check_structure(&at_limit), Ok(()));
        let over = heif(&[free(MAX_META_BYTES as usize - 19)]);
        assert_eq!(
            check_structure(&over),
            Err(HeifRefusal::MetaSize(MAX_META_BYTES + 1))
        );
        // The declared size counts, even when the file stops short of it.
        let mut cut = bmff(b"ftyp", b"heic\0\0\0\0mif1heic");
        cut.extend_from_slice(&(1u32 << 30).to_be_bytes());
        cut.extend_from_slice(b"meta\0\0\0\0");
        assert_eq!(check_structure(&cut), Err(HeifRefusal::MetaSize(1 << 30)));
        // A 64-bit size is read too.
        let mut large = bmff(b"ftyp", b"heic\0\0\0\0mif1heic");
        large.extend_from_slice(&1u32.to_be_bytes());
        large.extend_from_slice(b"meta");
        large.extend_from_slice(&(1u64 << 40).to_be_bytes());
        assert_eq!(check_structure(&large), Err(HeifRefusal::MetaSize(1 << 40)));
    }

    #[test]
    fn refuses_more_items_associations_or_references_than_allowed() {
        let too_many = |what, count| Err(HeifRefusal::TooMany { what, count });
        let iinf = |version: u8, count: u32| {
            let body = if version == 0 {
                u16::try_from(count).unwrap().to_be_bytes().to_vec()
            } else {
                count.to_be_bytes().to_vec()
            };
            full(b"iinf", version, &body)
        };
        assert_eq!(check_structure(&heif(&[iinf(0, 4096)])), Ok(()));
        assert_eq!(
            check_structure(&heif(&[iinf(0, 4097)])),
            too_many(Entries::Items, 4097)
        );
        assert_eq!(
            check_structure(&heif(&[iinf(1, 70_000)])),
            too_many(Entries::Items, 70_000)
        );

        let ipma = |count: u32| full(b"ipma", 0, &count.to_be_bytes());
        assert_eq!(
            check_structure(&heif(&[bmff(b"iprp", &ipma(4096))])),
            Ok(())
        );
        // Entries add up across `ipma` boxes, which `heic-rs` merges into one list.
        let two = bmff(b"iprp", &[ipma(3000), ipma(3000)].concat());
        assert_eq!(
            check_structure(&heif(&[two])),
            too_many(Entries::Associations, 6000)
        );

        let dimg = |count: u16| {
            let mut body = 1u16.to_be_bytes().to_vec();
            body.extend_from_slice(&count.to_be_bytes());
            body.resize(body.len() + usize::from(count) * 2, 0);
            bmff(b"dimg", &body)
        };
        // 192 tiles and a thumbnail reference.
        let grid = full(b"iref", 0, &[dimg(192), dimg(1)].concat());
        assert_eq!(check_structure(&heif(&[grid])), Ok(()));
        let huge = full(b"iref", 0, &[dimg(4000), dimg(100)].concat());
        assert_eq!(
            check_structure(&heif(&[huge])),
            too_many(Entries::References, 4102)
        );
    }

    #[test]
    fn refuses_zero_width_extents_and_too_many_extents() {
        // One zero-width extent is "the whole file"; several are the allocation bomb.
        assert_eq!(check_structure(&heif(&[iloc(3, 1, 0)])), Ok(()));
        assert_eq!(
            check_structure(&heif(&[iloc(3, 2, 0)])),
            Err(HeifRefusal::ZeroWidthExtents { extents: 2 })
        );
        assert_eq!(
            check_structure(&heif(&[iloc(1, 65535, 0)])),
            Err(HeifRefusal::ZeroWidthExtents { extents: 65535 })
        );
        // Ordinary 4-byte fields: 192 tiles of 3 extents pass; 16385 extents do not.
        assert_eq!(check_structure(&heif(&[iloc(192, 3, 4)])), Ok(()));
        assert_eq!(
            check_structure(&heif(&[iloc(2, 8193, 4)])),
            Err(HeifRefusal::TooMany {
                what: Entries::Extents,
                count: 16386
            })
        );
        let many = full(b"iloc", 1, &[0x44, 0, 0x13, 0x88]);
        assert_eq!(
            check_structure(&heif(&[many])),
            Err(HeifRefusal::TooMany {
                what: Entries::Locations,
                count: 5000
            })
        );
        // A cut-short `iloc` is the decoder's to report.
        let mut cut = iloc(4, 2, 4);
        cut.truncate(cut.len() - 5);
        assert_eq!(check_structure(&heif(&[cut])), Ok(()));

        // Version 1 and 2 extents may carry only an index: 4 bytes each, no offset or length.
        // Those are not zero-width, and the walk must step over them to reach the next item.
        let mut indexed = vec![0x00, 0x04];
        indexed.extend_from_slice(&2u16.to_be_bytes());
        for id in 1..=2u16 {
            indexed.extend_from_slice(&id.to_be_bytes());
            indexed.extend_from_slice(&[0, 0, 0, 0]); // construction method, data reference
            indexed.extend_from_slice(&3u16.to_be_bytes());
            indexed.extend_from_slice(&[0; 12]);
        }
        assert_eq!(
            check_structure(&heif(&[full(b"iloc", 1, &indexed)])),
            Ok(())
        );
    }

    /// Writes an SPS NAL unit (header included) for a `width` x `height` 4:2:0 picture with
    /// `sub_layers` extra temporal sub-layers, each with profile and level present.
    fn sps(width: u32, height: u32, sub_layers: u32) -> Vec<u8> {
        let mut bits = Vec::new();
        // `n` may exceed 64 for runs of zeros.
        let mut put = |v: u64, n: u32| {
            for i in (0..n).rev() {
                bits.push(v.checked_shr(i).map_or(0, |b| (b & 1) as u8));
            }
        };
        put(0, 4);
        put(u64::from(sub_layers), 3);
        put(1, 1);
        put(0, 96);
        for _ in 0..sub_layers {
            put(0b11, 2);
        }
        if sub_layers > 0 {
            put(0, 2 * (8 - sub_layers));
        }
        for _ in 0..sub_layers {
            put(0, 88 + 8);
        }
        let mut ue = |v: u32| {
            let code = u64::from(v) + 1;
            let n = 64 - code.leading_zeros();
            put(0, n - 1);
            put(code, n);
        };
        ue(0);
        ue(1);
        ue(width);
        ue(height);
        bits.resize(bits.len().next_multiple_of(8), 0);
        let mut nal = vec![NAL_SPS << 1, 1];
        let mut zeros = 0;
        for byte in bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, b| (a << 1) | b))
        {
            if zeros >= 2 && byte <= 3 {
                nal.push(0x03);
                zeros = 0;
            }
            nal.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        nal
    }

    #[test]
    fn reads_the_coded_size_the_decoder_allocates() {
        for (w, h, layers) in [
            (128, 96, 0),
            (16384, 16384, 0),
            (512, 512, 6),
            (1, 65535, 2),
        ] {
            let nal = sps(w, h, layers);
            assert_eq!(
                coded_size(&[&nal]),
                Some((w, h)),
                "{w}x{h}, {layers} layers"
            );
        }
        // The general profile is all zeros, so emulation prevention is exercised above; the
        // widest and tallest SPS count, and other NAL units are ignored.
        let (a, b) = (sps(4096, 64, 0), sps(64, 3072, 0));
        let vps = [32 << 1, 1, 0xFF, 0xFF];
        assert_eq!(coded_size(&[&vps, &a, &b]), Some((4096, 3072)));
        assert_eq!(coded_size(&[&vps]), None);
        let short = &a[..12];
        assert_eq!(coded_size(&[short]), None);
        assert_eq!(coded_size(&[]), None);
    }

    #[test]
    fn exp_golomb_reads_stop_at_the_largest_value() {
        // 31 zeros, a one, then 31 ones: 2^32 - 2.
        let mut bytes = vec![0u8; 3];
        bytes.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFE]);
        assert_eq!(Bits::new(&bytes).ue(), Some(u32::MAX - 1));
        assert_eq!(Bits::new(&[0u8; 8]).ue(), None);
    }
}
