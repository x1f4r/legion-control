//! Pictures that need a container walk before decoding: TIFF, camera raw and HEIC/HEIF.
//!
//! The node decides the family from magic bytes alone ([`sniff_picture_container`]) and hands the
//! already-open file to the sandboxed decode worker, which does everything else. It walks the
//! container, picks what to decode, predicts the heap that needs, and then either decodes within
//! its armed heap cap or asks the node to start it again with a larger one
//! ([`PictureRender::NeedsCap`]), exactly as embedded audio covers do. The node never parses these
//! structures itself.
//!
//! - **TIFF** decodes IFD0 with the `image` crate's TIFF decoder (uncompressed, LZW, Deflate,
//!   PackBits, JPEG and CCITT, 8/16-bit and float samples, strips or tiles), honouring the TIFF
//!   orientation tag. A TIFF that is too large to decode, or that the decoder refuses, falls back
//!   to an embedded JPEG preview when it has one.
//! - **Camera raw** (DNG, CR2, CR3, NEF, ARW, RAF, ORF, RW2, PEF, SRW and other TIFF-based raws)
//!   shows the embedded JPEG preview the camera wrote, found by [`super::picture_raw`]. The
//!   smallest preview that covers the requested size is used, so a grid thumbnail decodes a
//!   screen-sized preview rather than a 24 MP one. Raw files are read with positional reads only,
//!   so they may be larger than the 64 MiB limit that applies to files read whole.
//! - **HEIC/HEIF** decodes with [`super::picture_heif`].
//!
//! Orientation is applied after downscaling in every case, as for JPEG.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use image::{ImageDecoder as _, ImageFormat, ImageReader};
use legion_core::proto::{ErrorBody, ErrorCode};
use legion_os::capped_alloc;
use serde_json::json;

use super::picture_heif::{covers_target, decode_heif, is_heif_prefix, plan_heif};
use super::picture_raw::{
    MAX_PREVIEW_BYTES, PreviewRange, RawLayout, RawPreviews, TiffMainImage, TiffRefusal,
    jpeg_frame, locate_raw_previews, sniff_raw_layout,
};
use super::thumb::{
    ThumbFit, decode_and_render_image_checked, render_decoded_image, render_from_decoder,
    select_decode_source,
};
use super::thumb_cache::CachedThumb;
use super::thumb_probe::{
    HEADER_PEEK_BYTES, ImageProfile, ImageSubtype, MAX_IMAGE_DECODE_BYTES, estimate_peak_bytes,
    image_limits, scan_jpeg_metadata, target_output_overhead_bytes,
};
use super::thumb_worker::heap_cap_from_estimate;

/// Heap cap a picture worker starts with (112 MiB, the same as embedded audio covers): enough to
/// walk any container, read a screen-sized raw preview or a 12 MP HEIC, and decode it, so most
/// pictures need one launch. Larger pictures ask for exactly what they need.
pub(crate) const PICTURE_INITIAL_HEAP_CAP_BYTES: u64 = 112 * 1024 * 1024;
/// Largest camera raw or TIFF-structured file accepted (1 GiB). Only metadata and one preview are
/// read from it, so its size costs nothing; the limit only refuses absurd inputs.
pub(crate) const MAX_RAW_SOURCE_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest file read whole into the worker (HEIC/HEIF and TIFF decoded directly), matching the
/// 64 MiB source limit of the other picture formats.
pub(crate) const MAX_WHOLE_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Fixed allowance for TIFF decoder state and strip buffers (4 MiB).
const TIFF_FIXED_OVERHEAD_BYTES: u64 = 4 * 1024 * 1024;

/// File extensions of camera raw formats, used only to prefer the embedded preview over IFD0 for
/// TIFF-structured files whose structure does not show raw data plainly.
const RAW_EXTENSIONS: [&str; 15] = [
    "dng", "cr2", "cr3", "nef", "nrw", "arw", "srf", "sr2", "raf", "orf", "rw2", "pef", "srw",
    "dcr", "kdc",
];

/// A picture family that the worker opens as a container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PictureContainer {
    /// TIFF-structured: plain TIFF and the TIFF-based raws (DNG, CR2, NEF, ARW, PEF, SRW, ...).
    Tiff,
    /// Olympus ORF.
    Orf,
    /// Panasonic RW2.
    Rw2,
    /// Fujifilm RAF.
    Raf,
    /// Canon CR3.
    Cr3,
    /// HEIC/HEIF with HEVC-coded pictures.
    Heif,
}

impl PictureContainer {
    /// Spelling passed to the worker on its command line.
    pub(crate) const fn cli_name(self) -> &'static str {
        match self {
            PictureContainer::Tiff => "tiff",
            PictureContainer::Orf => "orf",
            PictureContainer::Rw2 => "rw2",
            PictureContainer::Raf => "raf",
            PictureContainer::Cr3 => "cr3",
            PictureContainer::Heif => "heif",
        }
    }

    /// Parses [`Self::cli_name`].
    pub(crate) fn from_cli_name(name: &str) -> Option<Self> {
        [
            PictureContainer::Tiff,
            PictureContainer::Orf,
            PictureContainer::Rw2,
            PictureContainer::Raf,
            PictureContainer::Cr3,
            PictureContainer::Heif,
        ]
        .into_iter()
        .find(|c| c.cli_name() == name)
    }

    /// Largest file size accepted for this family.
    pub(crate) const fn max_source_bytes(self) -> u64 {
        match self {
            PictureContainer::Heif => MAX_WHOLE_SOURCE_BYTES,
            _ => MAX_RAW_SOURCE_BYTES,
        }
    }

    const fn raw_layout(self) -> Option<RawLayout> {
        match self {
            PictureContainer::Tiff => Some(RawLayout::Tiff),
            PictureContainer::Orf => Some(RawLayout::Orf),
            PictureContainer::Rw2 => Some(RawLayout::Rw2),
            PictureContainer::Raf => Some(RawLayout::Raf),
            PictureContainer::Cr3 => Some(RawLayout::Cr3),
            PictureContainer::Heif => None,
        }
    }
}

/// Decides the container family from the first bytes of a file (at least 64 are needed to see a
/// HEIF `ftyp` box's compatible brands).
pub(crate) fn sniff_picture_container(prefix: &[u8]) -> Option<PictureContainer> {
    if let Some(layout) = sniff_raw_layout(prefix) {
        return Some(match layout {
            RawLayout::Tiff => PictureContainer::Tiff,
            RawLayout::Orf => PictureContainer::Orf,
            RawLayout::Rw2 => PictureContainer::Rw2,
            RawLayout::Raf => PictureContainer::Raf,
            RawLayout::Cr3 => PictureContainer::Cr3,
        });
    }
    is_heif_prefix(prefix).then_some(PictureContainer::Heif)
}

/// What one render attempt produced.
#[derive(Debug)]
pub(crate) enum PictureRender {
    /// The finished thumbnail.
    Thumb(CachedThumb),
    /// The chosen decode needs this larger heap cap; start the worker again with it.
    NeedsCap(u64),
}

/// The heap cap the worker armed and whether it may ask for a larger one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CapPolicy {
    /// The armed cap, or `None` when decoding in-process without one (test binaries).
    pub(crate) heap_cap: Option<u64>,
    /// True on the first launch: a decode that needs more asks for it instead of trying.
    pub(crate) allow_needs_cap: bool,
}

/// What the armed heap cap says about one planned decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    /// Go ahead. `needed` is the cap the decode is predicted to need when the armed one covers
    /// it, for [`CapPolicy::commit`].
    Decode { needed: Option<u64> },
    /// The decode needs a larger cap than this launch armed; reply with it.
    NeedsCap(u64),
}

/// Whether a decode is the last one this attempt can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fallback {
    /// Another rendering is tried if this one fails, so the armed cap must stay as it is.
    Remains,
    /// Nothing is tried after this decode.
    None,
}

impl CapPolicy {
    /// Checks a decode's predicted peak against the armed cap without changing the cap.
    ///
    /// On a relaunch (`allow_needs_cap` false) a decode that predicts more than the armed cap
    /// still runs under it: the cap was sized from what the first launch asked for, and stops the
    /// decode if the larger prediction was right.
    fn check(self, estimated_peak_bytes: u64, size: u32) -> Admission {
        let Some(cap) = self.heap_cap else {
            return Admission::Decode { needed: None };
        };
        let needed = heap_cap_from_estimate(
            estimated_peak_bytes.saturating_add(target_output_overhead_bytes(size)),
        );
        if needed > cap && self.allow_needs_cap {
            return Admission::NeedsCap(needed);
        }
        Admission::Decode {
            needed: (needed <= cap).then_some(needed),
        }
    }

    /// Lowers the armed cap to `needed` immediately before the last decode an attempt can run,
    /// so a lying file is stopped as tightly as a standalone picture would be.
    ///
    /// The cap can only go down. Lowering it for a decode that may fail and hand over to another
    /// rendering would leave that rendering under a cap sized for something else, so while a
    /// fallback remains the armed cap is kept.
    fn commit(self, needed: Option<u64>, fallback: Fallback) {
        if fallback == Fallback::Remains || self.heap_cap.is_none() {
            return;
        }
        if let Some(tight) = needed.and_then(|n| usize::try_from(n).ok()) {
            capped_alloc::tighten_memory_cap(tight);
        }
    }
}

/// One thumbnail request handed to [`render_container_picture`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct PictureRequest<'a> {
    /// Path used in messages only; nothing is opened by path.
    pub(crate) label: &'a Path,
    pub(crate) size: u32,
    pub(crate) fit: ThumbFit,
    pub(crate) policy: CapPolicy,
}

/// Renders a thumbnail for a container picture read through `file` (positioned anywhere; the
/// file is read with absolute seeks).
pub(crate) fn render_container_picture(
    file: &mut File,
    file_len: u64,
    container: PictureContainer,
    req: PictureRequest<'_>,
    abort: &AtomicBool,
) -> Result<PictureRender, ErrorBody> {
    if file_len > container.max_source_bytes() {
        return Err(source_too_large(
            req.label,
            file_len,
            container.max_source_bytes(),
        ));
    }
    let Some(layout) = container.raw_layout() else {
        return render_heif(file, file_len, req, abort);
    };

    let found = locate_raw_previews(file, file_len, layout)
        .map_err(|err| super::map_io_error("read", req.label, err))?;
    check_abort(req.label, abort)?;

    let raw_named = has_raw_extension(req.label);
    let decode_main_first =
        container == PictureContainer::Tiff && !found.has_raw_markers && !raw_named;
    if decode_main_first {
        let fallback = if found.previews.is_empty() {
            Fallback::None
        } else {
            Fallback::Remains
        };
        match render_tiff_main(file, file_len, &found, req, fallback, abort) {
            Ok(done) => return Ok(done),
            Err(err) if fallback == Fallback::None || is_terminal(&err) => return Err(err),
            Err(_) => {}
        }
    }
    // A DNG or TIFF-based raw whose previews all fail may still hold an ordinary IFD0 picture.
    let main_after_previews = container == PictureContainer::Tiff
        && !decode_main_first
        && found
            .main_image
            .is_some_and(|m| is_plain_picture(m) && m.layout_refusal().is_none());
    let fallback = if main_after_previews {
        Fallback::Remains
    } else {
        Fallback::None
    };
    match render_best_preview(file, &found, req, fallback, abort) {
        Ok(done) => Ok(done),
        Err(err) if main_after_previews && !is_terminal(&err) => {
            render_tiff_main(file, file_len, &found, req, Fallback::None, abort).or(Err(err))
        }
        Err(err) => Err(err),
    }
}

/// Errors that end the attempt instead of trying another rendering: cancellation-like aborts and
/// a file that changed while being read.
fn is_terminal(err: &ErrorBody) -> bool {
    matches!(err.code, ErrorCode::Timeout | ErrorCode::Conflict)
}

fn render_heif(
    file: &mut File,
    file_len: u64,
    req: PictureRequest<'_>,
    abort: &AtomicBool,
) -> Result<PictureRender, ErrorBody> {
    let bytes = read_whole(file, file_len, req.label)?;
    let plan = plan_heif(req.label, &bytes, req.size, req.fit)?;
    let needed = match req.policy.check(plan.estimated_peak_bytes, req.size) {
        Admission::NeedsCap(needed) => return Ok(PictureRender::NeedsCap(needed)),
        Admission::Decode { needed } => needed,
    };
    check_abort(req.label, abort)?;
    req.policy.commit(needed, Fallback::None);
    let img = decode_heif(req.label, &bytes, &plan)?;
    drop(bytes);
    render_decoded_image(req.label, img, plan.orientation, req.size, req.fit, abort)
        .map(PictureRender::Thumb)
}

/// A validated embedded JPEG and what decoding it would cost.
#[derive(Clone, Copy, Debug)]
struct PreviewChoice {
    range: PreviewRange,
    width: u32,
    height: u32,
    /// The JPEG's coding, as its header states it; named in a too-large refusal.
    subtype: ImageSubtype,
    estimated_peak_bytes: u64,
}

/// What [`choose_preview`] found among the candidates.
#[derive(Clone, Copy, Debug)]
enum PreviewPick {
    /// No candidate is a JPEG the decoder accepts.
    None,
    /// Every decodable preview needs more than the per-image decode cap; this is the smallest.
    TooLarge(PreviewChoice),
    Use(PreviewChoice),
}

/// Reads the header of every candidate, keeps the decodable JPEGs within the decode cap, and picks
/// the smallest one that covers the requested size (or else the largest).
fn choose_preview(
    file: &mut File,
    found: &RawPreviews,
    size: u32,
    fit: ThumbFit,
) -> Result<PreviewPick, std::io::Error> {
    let mut valid = Vec::new();
    for range in &found.previews {
        let head_len = range.len.min(HEADER_PEEK_BYTES as u64);
        let Some(head) = read_range(file, range.offset, head_len)? else {
            continue;
        };
        let Some(frame) = jpeg_frame(&head).filter(|f| f.is_decodable()) else {
            continue;
        };
        let subtype = scan_jpeg_metadata(&head)
            .subtype
            .unwrap_or(ImageSubtype::JpegProgressiveOther);
        let source = usize::try_from(range.len).unwrap_or(usize::MAX);
        valid.push(PreviewChoice {
            range: *range,
            width: frame.width,
            height: frame.height,
            subtype,
            estimated_peak_bytes: estimate_peak_bytes(frame.width, frame.height, subtype, source),
        });
    }
    let area = |c: &PreviewChoice| u64::from(c.width) * u64::from(c.height);
    let (within_cap, over_cap): (Vec<PreviewChoice>, Vec<PreviewChoice>) = valid
        .into_iter()
        .partition(|c| c.estimated_peak_bytes <= MAX_IMAGE_DECODE_BYTES);
    if within_cap.is_empty() {
        return Ok(over_cap
            .into_iter()
            .min_by_key(|c| c.estimated_peak_bytes)
            .map_or(PreviewPick::None, PreviewPick::TooLarge));
    }
    let smallest_covering = within_cap
        .iter()
        .filter(|c| covers_target(c.width, c.height, size, fit))
        .min_by_key(|c| area(c))
        .copied();
    Ok(smallest_covering
        .or_else(|| within_cap.iter().max_by_key(|c| area(c)).copied())
        .map_or(PreviewPick::None, PreviewPick::Use))
}

fn render_best_preview(
    file: &mut File,
    found: &RawPreviews,
    req: PictureRequest<'_>,
    fallback: Fallback,
    abort: &AtomicBool,
) -> Result<PictureRender, ErrorBody> {
    let pick = choose_preview(file, found, req.size, req.fit)
        .map_err(|err| super::map_io_error("read", req.label, err))?;
    let choice = match pick {
        PreviewPick::Use(choice) => choice,
        PreviewPick::None => return Err(no_preview(req.label)),
        PreviewPick::TooLarge(choice) => {
            let profile = ImageProfile {
                format: ImageFormat::Jpeg,
                subtype: choice.subtype,
                width: choice.width,
                height: choice.height,
                estimated_peak_bytes: choice.estimated_peak_bytes,
            };
            return Err(super::thumb_probe::too_large_error(req.label, &profile));
        }
    };
    let needed = match req.policy.check(choice.estimated_peak_bytes, req.size) {
        Admission::NeedsCap(needed) => return Ok(PictureRender::NeedsCap(needed)),
        Admission::Decode { needed } => needed,
    };
    check_abort(req.label, abort)?;
    let bytes = read_range(file, choice.range.offset, choice.range.len)
        .map_err(|err| super::map_io_error("read", req.label, err))?
        .ok_or_else(|| super::thumb::changed_while_reading(req.label))?;
    let (decode_bytes, profile, jpeg_orientation) = select_decode_source(req.label, bytes)?;
    // The container's orientation describes the previews as stored; previews in containers
    // without one (RAF) carry their own EXIF orientation.
    let orientation = found.orientation.or(jpeg_orientation);
    req.policy.commit(needed, fallback);
    decode_and_render_image_checked(
        req.label,
        decode_bytes,
        profile,
        orientation,
        req.size,
        req.fit,
        abort,
    )
    .map(PictureRender::Thumb)
}

/// True when IFD0 describes an ordinary picture rather than raw sensor data.
fn is_plain_picture(main: TiffMainImage) -> bool {
    !matches!(main.photometric, Some(32803 | 34892)) && main.width > 0 && main.height > 0
}

/// Bytes per pixel of the buffer the TIFF decoder produces for IFD0.
fn tiff_output_bytes_per_pixel(main: TiffMainImage) -> u64 {
    let bytes_per_sample = match main.bits_per_sample {
        0..=8 => 1,
        9..=16 => 2,
        _ => 4,
    };
    // Palette pictures expand to RGB; everything else keeps its samples (CMYK converts to RGB in
    // place of the four samples it had).
    let samples = if main.photometric == Some(3) {
        3
    } else {
        u64::from(main.samples_per_pixel.clamp(1, 4))
    };
    samples * bytes_per_sample
}

/// Predicted peak for decoding IFD0 into `bytes_per_pixel`: the file, the decoder's own buffer
/// and the picture it copies into, plus fixed decoder state.
fn tiff_estimate(main: TiffMainImage, bytes_per_pixel: u64, file_len: u64) -> u64 {
    let pixels = u64::from(main.width).saturating_mul(u64::from(main.height));
    let output = pixels.saturating_mul(bytes_per_pixel);
    file_len
        .saturating_add(output.saturating_mul(2))
        .saturating_add(TIFF_FIXED_OVERHEAD_BYTES)
}

/// Decodes IFD0 of a plain TIFF (or the ordinary picture of a TIFF-based raw).
///
/// IFD0 is parsed once, by the decoder that then decodes it. The cap is checked first against
/// the locator's estimate, then against the decoder's own pixel format when that is wider (a
/// file may write BitsPerSample in a type the locator reads differently), and lowered only after
/// both, right before the decode, when no other rendering remains.
fn render_tiff_main(
    file: &mut File,
    file_len: u64,
    found: &RawPreviews,
    req: PictureRequest<'_>,
    fallback: Fallback,
    abort: &AtomicBool,
) -> Result<PictureRender, ErrorBody> {
    let main = found
        .main_image
        .filter(|m| is_plain_picture(*m))
        .ok_or_else(|| no_preview(req.label))?;
    if let Some(refusal) = main.layout_refusal() {
        return Err(layout_refused(req.label, refusal));
    }
    if file_len > MAX_WHOLE_SOURCE_BYTES {
        return Err(source_too_large(
            req.label,
            file_len,
            MAX_WHOLE_SOURCE_BYTES,
        ));
    }
    let profile = ImageProfile {
        format: ImageFormat::Tiff,
        subtype: ImageSubtype::Tiff,
        width: main.width,
        height: main.height,
        estimated_peak_bytes: tiff_estimate(main, tiff_output_bytes_per_pixel(main), file_len),
    };
    if !profile.fits_cap() {
        return Err(super::thumb_probe::too_large_error(req.label, &profile));
    }
    let mut needed = match req.policy.check(profile.estimated_peak_bytes, req.size) {
        Admission::NeedsCap(needed) => return Ok(PictureRender::NeedsCap(needed)),
        Admission::Decode { needed } => needed,
    };
    check_abort(req.label, abort)?;
    let bytes = read_whole(file, file_len, req.label)?;

    // The decoder reads IFD0 the same way the locator did; refuse a disagreement rather than
    // decode a picture of a size nobody admitted.
    let mut reader = ImageReader::with_format(Cursor::new(&bytes[..]), ImageFormat::Tiff);
    reader.limits(image_limits());
    let decoder = reader.into_decoder().map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot decode {}: {err}.", req.label.display()),
        )
        .with_hint("The TIFF may use a compression or colour layout this node cannot decode.")
    })?;
    let (w, h) = decoder.dimensions();
    if (w, h) != (main.width, main.height) {
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{} reported inconsistent TIFF dimensions ({w}x{h} vs {}x{}).",
                req.label.display(),
                main.width,
                main.height
            ),
        ));
    }
    let decoded_bpp = u64::from(decoder.color_type().bytes_per_pixel());
    if decoded_bpp > tiff_output_bytes_per_pixel(main) {
        let refined = ImageProfile {
            estimated_peak_bytes: tiff_estimate(main, decoded_bpp, file_len),
            ..profile
        };
        if !refined.fits_cap() {
            return Err(super::thumb_probe::too_large_error(req.label, &refined));
        }
        needed = match req.policy.check(refined.estimated_peak_bytes, req.size) {
            Admission::NeedsCap(needed) => return Ok(PictureRender::NeedsCap(needed)),
            Admission::Decode { needed } => needed,
        };
    }
    check_abort(req.label, abort)?;
    req.policy.commit(needed, fallback);
    render_from_decoder(req.label, decoder, None, req.size, req.fit, abort)
        .map(PictureRender::Thumb)
}

fn has_raw_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| RAW_EXTENSIONS.iter().any(|r| r.eq_ignore_ascii_case(ext)))
}

fn check_abort(label: &Path, abort: &AtomicBool) -> Result<(), ErrorBody> {
    if abort.load(Ordering::Acquire) {
        return Err(ErrorBody::new(
            ErrorCode::Timeout,
            format!("Decoding {} was aborted.", label.display()),
        ));
    }
    Ok(())
}

/// Reads `len` bytes at `offset`; `Ok(None)` when the file is shorter than that now.
fn read_range(file: &mut File, offset: u64, len: u64) -> std::io::Result<Option<Vec<u8>>> {
    if len > MAX_PREVIEW_BYTES {
        return Ok(None);
    }
    let Ok(len_usize) = usize::try_from(len) else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(len_usize);
    file.take(len).read_to_end(&mut buf)?;
    Ok((buf.len() == len_usize).then_some(buf))
}

/// Reads the whole file (at most [`MAX_WHOLE_SOURCE_BYTES`]) and checks it still has `file_len`
/// bytes.
fn read_whole(file: &mut File, file_len: u64, label: &Path) -> Result<Vec<u8>, ErrorBody> {
    if file_len > MAX_WHOLE_SOURCE_BYTES {
        return Err(source_too_large(label, file_len, MAX_WHOLE_SOURCE_BYTES));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|err| super::map_io_error("seek", label, err))?;
    let mut bytes = Vec::with_capacity(usize::try_from(file_len).unwrap_or(0).saturating_add(1));
    file.take(MAX_WHOLE_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| super::map_io_error("read", label, err))?;
    if bytes.len() as u64 != file_len {
        return Err(super::thumb::changed_while_reading(label));
    }
    Ok(bytes)
}

fn source_too_large(label: &Path, file_len: u64, limit: u64) -> ErrorBody {
    let limit_mib = limit / (1024 * 1024);
    ErrorBody::new(
        ErrorCode::Failed,
        format!(
            "{} is {file_len} bytes, exceeding the {limit_mib} MiB thumbnail source limit for this kind of picture.",
            label.display()
        ),
    )
    .with_hint("Open or download the file directly instead.")
    .with_details(json!({ "reason": "too_large", "limit_bytes": limit }))
}

/// The error for an IFD0 layout refused before decoding. It is not terminal, so a raw file's
/// embedded preview is still tried.
fn layout_refused(label: &Path, refusal: TiffRefusal) -> ErrorBody {
    let message = format!("{}: the picture {}.", label.display(), refusal.describe());
    if refusal.is_unsupported_feature() {
        return ErrorBody::new(ErrorCode::Unsupported, message)
            .with_hint("Open or download the original picture instead.")
            .with_details(json!({ "reason": "unsupported_feature", "format": "TIFF" }));
    }
    ErrorBody::new(ErrorCode::Failed, message)
        .with_hint("The file may be corrupted or built to waste memory; open or download the original instead.")
        .with_details(json!({ "reason": "malformed", "format": "TIFF" }))
}

fn no_preview(label: &Path) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!(
            "{} has no embedded preview or picture this node can decode.",
            label.display()
        ),
    )
    .with_hint("Camera raw files are shown through the JPEG preview the camera embeds; open or download the original to see this one.")
    .with_details(json!({ "reason": "no_preview" }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn every_raw_extension_is_a_picture_the_media_table_thumbnails() {
        use legion_core::media::{Category, ViewerMode, lookup_extension};
        for ext in RAW_EXTENSIONS {
            let entry = lookup_extension(ext).unwrap_or_else(|| panic!("{ext} is not listed"));
            assert_eq!(entry.category, Category::Image, "{ext}");
            assert_eq!(entry.viewer_mode, ViewerMode::ThumbOrFallback, "{ext}");
        }
    }

    #[test]
    fn sniffs_containers_and_leaves_web_formats_alone() {
        assert_eq!(
            sniff_picture_container(b"II*\0\x08\0\0\0"),
            Some(PictureContainer::Tiff)
        );
        assert_eq!(
            sniff_picture_container(b"IIRO\x08\0\0\0"),
            Some(PictureContainer::Orf)
        );
        assert_eq!(
            sniff_picture_container(b"\0\0\0\x18ftypheic\0\0\0\0mif1heic"),
            Some(PictureContainer::Heif)
        );
        assert_eq!(sniff_picture_container(b"\xFF\xD8\xFF\xE0\0\x10JFIF"), None);
        assert_eq!(sniff_picture_container(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(sniff_picture_container(b"RIFF\0\0\0\0WEBPVP8 "), None);
    }

    #[test]
    fn cli_names_round_trip() {
        for c in [
            PictureContainer::Tiff,
            PictureContainer::Orf,
            PictureContainer::Rw2,
            PictureContainer::Raf,
            PictureContainer::Cr3,
            PictureContainer::Heif,
        ] {
            assert_eq!(PictureContainer::from_cli_name(c.cli_name()), Some(c));
        }
        assert_eq!(PictureContainer::from_cli_name("jpeg"), None);
    }

    #[test]
    fn tiff_estimate_pays_for_two_output_buffers() {
        let main = TiffMainImage {
            width: 4000,
            height: 3000,
            samples_per_pixel: 3,
            bits_per_sample: 16,
            photometric: Some(2),
            compression: Some(5),
            ..TiffMainImage::default()
        };
        assert_eq!(tiff_output_bytes_per_pixel(main), 6);
        let est = tiff_estimate(main, tiff_output_bytes_per_pixel(main), 10 * 1024 * 1024);
        assert_eq!(
            est,
            10 * 1024 * 1024 + 2 * 12_000_000 * 6 + TIFF_FIXED_OVERHEAD_BYTES
        );
        let palette = TiffMainImage {
            samples_per_pixel: 1,
            bits_per_sample: 8,
            photometric: Some(3),
            ..main
        };
        assert_eq!(tiff_output_bytes_per_pixel(palette), 3);
        assert!(!is_plain_picture(TiffMainImage {
            photometric: Some(32803),
            ..main
        }));
    }

    #[test]
    fn cap_check_asks_only_on_the_first_launch_and_never_changes_the_cap() {
        let mib = 1024 * 1024;
        let first = CapPolicy {
            heap_cap: Some(112 * mib),
            allow_needs_cap: true,
        };
        let small = 10 * mib;
        let large = 200 * mib;
        let Admission::Decode { needed: Some(n) } = first.check(small, 256) else {
            panic!("a small decode fits the armed cap");
        };
        assert!(n < 112 * mib);
        assert!(matches!(first.check(large, 256), Admission::NeedsCap(n) if n > 112 * mib));
        // A relaunch never asks again and never lowers the cap for a decode it cannot cover.
        let relaunch = CapPolicy {
            allow_needs_cap: false,
            ..first
        };
        assert_eq!(
            relaunch.check(large, 256),
            Admission::Decode { needed: None }
        );
        // In-process decoding has no cap to check.
        let uncapped = CapPolicy {
            heap_cap: None,
            allow_needs_cap: false,
        };
        assert_eq!(
            uncapped.check(large, 256),
            Admission::Decode { needed: None }
        );
    }

    #[test]
    fn raw_extensions_are_recognised_case_insensitively() {
        assert!(has_raw_extension(Path::new("/home/me/DSC_0001.NEF")));
        assert!(has_raw_extension(Path::new("/home/me/IMG_0001.dng")));
        assert!(!has_raw_extension(Path::new("/home/me/scan.tif")));
        assert!(!has_raw_extension(Path::new("/home/me/noext")));
    }
}
