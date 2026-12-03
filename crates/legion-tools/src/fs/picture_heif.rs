//! HEIC and HEIF stills for `fs.thumb`, decoded by the pure-Rust `heic-rs` crate inside the
//! sandboxed worker.
//!
//! `heic-rs` has no `unsafe` code and no dependencies, refuses declared sizes past a pixel ceiling
//! before allocating, and decodes serially when its `rayon` feature is off (the worker's seccomp
//! filter forbids creating threads). It decodes the HEVC still-picture profile that phones and
//! cameras write, grid-tiled pictures included.
//!
//! Choosing what to decode: HEIC files from phones carry a small thumbnail item (an iPhone's is
//! 320x240) next to the full picture. When that thumbnail already covers the requested size, it is
//! decoded instead of the 12-48 MP picture. When the full picture would need more than the
//! per-image decode cap, the largest thumbnail is used rather than failing, as with JPEG's
//! embedded previews.
//!
//! Orientation: HEIF states rotation and mirroring as `irot` and `imir` properties, which readers
//! must apply; the EXIF orientation inside a HEIC is informational and is ignored, as applying both
//! would rotate twice. The rotation and mirroring are applied after downscaling (like JPEG's EXIF
//! orientation) so a rotated photo never needs a second full-size buffer. A clean-aperture crop
//! (`clap`) is rare and must happen before scaling, so files with one apply every transform at
//! full size, and the estimate pays for that.
//!
//! `heic-rs` 0.1.5 reads the `imir` axis the other way round from libheif, Apple's decoder and
//! the other Rust HEIF crates (axis 0 swaps top and bottom, axis 1 swaps left and right; libheif
//! also writes files that way). Its own transform step is therefore never used for mirrors as
//! read: [`shown_transforms`] swaps the two before anything is applied.

use std::path::Path;

use heic_rs::context::Context;
use heic_rs::meta::iref::{RefKind, sources};
use heic_rs::props::Transform;
use heic_rs::{ChromaFormat, DecodeOptions, PixelLayout};
use image::metadata::Orientation;
use image::{DynamicImage, GrayImage, ImageBuffer, RgbImage, RgbaImage};
use legion_core::proto::{ErrorBody, ErrorCode};
use serde_json::json;

use super::heif_guard::{self, HeifRefusal};
use super::thumb::ThumbFit;
use super::thumb_probe::MAX_IMAGE_DECODE_BYTES;

/// Fixed allowance for decoder state, parameter sets and the colour tables (4 MiB).
const HEIF_FIXED_OVERHEAD_BYTES: u64 = 4 * 1024 * 1024;
/// Largest thumbnail item considered (16 MP); larger "thumbnails" are treated as absent.
const MAX_THUMBNAIL_PIXELS: u64 = 16 * 1024 * 1024;
/// HEVC coding tree blocks are at most 64x64, so decoded planes are padded up to that.
const HEVC_CTB: u64 = 64;

/// Brands whose pictures are HEVC-coded.
const HEVC_BRANDS: [&[u8; 4]; 8] = [
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs",
];
/// Generic image-file brands that say nothing about the codec on their own.
const GENERIC_BRANDS: [&[u8; 4]; 2] = [b"mif1", b"msf1"];

/// True when `prefix` starts with an ISO base media `ftyp` box that names an HEVC-coded HEIF
/// brand, either as the major brand or (for the generic `mif1`/`msf1`) among the compatible
/// brands. AVIF and other codecs are not claimed.
pub(crate) fn is_heif_prefix(prefix: &[u8]) -> bool {
    if prefix.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let Some(size) = prefix
        .get(..4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_be_bytes)
    else {
        return false;
    };
    let Some(major) = prefix.get(8..12) else {
        return false;
    };
    if HEVC_BRANDS.iter().any(|b| b.as_slice() == major) {
        return true;
    }
    if !GENERIC_BRANDS.iter().any(|b| b.as_slice() == major) {
        return false;
    }
    let end = usize::try_from(size)
        .unwrap_or(0)
        .min(prefix.len())
        .min(256);
    prefix.get(16..end).is_some_and(|brands| {
        brands
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| HEVC_BRANDS.contains(&b))
    })
}

/// Which item of the file is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeifSource {
    /// The primary picture. `transform_at_full_size` is set when a `clap` crop forces every
    /// transform to be applied before downscaling.
    Primary { transform_at_full_size: bool },
    /// A thumbnail item linked to the primary picture by a `thmb` reference.
    Thumbnail { item: u32 },
}

/// The decode decided for one file, with its predicted peak heap use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeifPlan {
    pub(crate) source: HeifSource,
    /// Width of the picture as finally shown (after rotation).
    pub(crate) width: u32,
    /// Height of the picture as finally shown.
    pub(crate) height: u32,
    /// Predicted peak heap bytes, including one copy of the file.
    pub(crate) estimated_peak_bytes: u64,
    /// Rotation and mirroring still to apply after downscaling.
    pub(crate) orientation: Orientation,
    pub(crate) has_alpha: bool,
}

/// True when a picture of `width` x `height` already covers a `size` thumbnail in `fit` mode
/// without upscaling.
pub(crate) fn covers_target(width: u32, height: u32, size: u32, fit: ThumbFit) -> bool {
    match fit {
        ThumbFit::Cover => width.min(height) >= size,
        ThumbFit::Contain => width.max(height) >= size,
    }
}

/// Reads the file's structure and decides which item to decode and how much memory it needs.
///
/// The structure is checked against [`heif_guard`]'s limits before `heic-rs` parses it, and the
/// item chosen is checked against what its HEVC parameter sets make the decoder allocate.
pub(crate) fn plan_heif(
    path: &Path,
    bytes: &[u8],
    size: u32,
    fit: ThumbFit,
) -> Result<HeifPlan, ErrorBody> {
    heif_guard::check_structure(bytes).map_err(|refusal| structure_refused(path, refusal))?;
    let info = heic_rs::probe(bytes).map_err(|err| heif_error(path, &err))?;
    let ctx = Context::open(bytes).map_err(|err| heif_error(path, &err))?;
    let primary = ctx.meta.primary;
    let props = ctx.props(primary).map_err(|err| heif_error(path, &err))?;
    let has_crop = props
        .transforms
        .iter()
        .any(|t| matches!(t, Transform::Crop(_)));
    let source_bytes = bytes.len() as u64;

    let coded_pixels = match info.grid {
        Some(g) => u64::from(g.rows)
            .saturating_mul(u64::from(g.columns))
            .saturating_mul(padded(u64::from(g.tile_width)))
            .saturating_mul(padded(u64::from(g.tile_height))),
        None => {
            padded(u64::from(info.coded_width)).saturating_mul(padded(u64::from(info.coded_height)))
        }
    };
    let output_pixels = u64::from(info.coded_width).saturating_mul(u64::from(info.coded_height));
    let layout = if info.has_alpha {
        PixelLayout::Rgba8
    } else {
        PixelLayout::Rgb8
    };
    let primary_estimate = estimate_peak(
        source_bytes,
        coded_pixels,
        output_pixels,
        info.chroma,
        info.has_alpha,
        layout,
        has_crop,
    );

    let thumbs = affordable_thumbnails(thumbnail_items(&ctx, primary), source_bytes);
    let primary_facts = PrimaryFacts {
        pixels: output_pixels,
        fits: primary_estimate <= MAX_IMAGE_DECODE_BYTES,
        has_alpha: info.has_alpha,
    };
    match choose_source(&thumbs, primary_facts, size, fit) {
        Choice::Thumbnail(t) => Ok(thumbnail_plan(source_bytes, t)),
        Choice::Primary => {
            check_primary_frames(path, &ctx, primary, &info, coded_pixels)?;
            Ok(HeifPlan {
                source: HeifSource::Primary {
                    transform_at_full_size: has_crop,
                },
                width: info.width,
                height: info.height,
                estimated_peak_bytes: primary_estimate,
                orientation: if has_crop {
                    Orientation::NoTransforms
                } else {
                    orientation_of(&shown_transforms(&props.transforms))
                },
                has_alpha: info.has_alpha,
            })
        }
        Choice::TooLarge => Err(too_large_heif(path, &info, primary_estimate)),
    }
}

/// What [`choose_source`] needs to know about the primary picture.
#[derive(Clone, Copy, Debug)]
struct PrimaryFacts {
    /// Coded pixels, to compare with a thumbnail's.
    pixels: u64,
    /// True when decoding it stays within the per-image decode cap.
    fits: bool,
    has_alpha: bool,
}

/// The item [`choose_source`] picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice<'a> {
    Thumbnail(&'a ThumbItem),
    Primary,
    TooLarge,
}

/// Picks what to decode among `thumbs` (those within the decode cap, smallest first) and the
/// primary picture.
///
/// The smallest thumbnail that covers the requested size, as shown after its own crop and
/// rotation, wins over a larger primary picture; then the primary picture when it fits the cap;
/// then the largest thumbnail. Thumbnails are decoded without alpha, so a transparent primary
/// picture that fits is always preferred.
fn choose_source<'a>(
    thumbs: &'a [ThumbItem],
    primary: PrimaryFacts,
    size: u32,
    fit: ThumbFit,
) -> Choice<'a> {
    let keep_transparency = primary.has_alpha && primary.fits;
    if !keep_transparency
        && let Some(t) = thumbs.iter().find(|t| {
            covers_target(t.shown_width, t.shown_height, size, fit) && t.pixels() < primary.pixels
        })
    {
        return Choice::Thumbnail(t);
    }
    if primary.fits {
        return Choice::Primary;
    }
    thumbs.last().map_or(Choice::TooLarge, Choice::Thumbnail)
}

/// Keeps the thumbnails whose decode, in a file of `source_bytes`, stays within the per-image
/// decode cap.
fn affordable_thumbnails(mut thumbs: Vec<ThumbItem>, source_bytes: u64) -> Vec<ThumbItem> {
    thumbs
        .retain(|t| thumbnail_plan(source_bytes, t).estimated_peak_bytes <= MAX_IMAGE_DECODE_BYTES);
    thumbs
}

/// The plan for decoding thumbnail `t` of a file of `source_bytes`.
fn thumbnail_plan(source_bytes: u64, t: &ThumbItem) -> HeifPlan {
    HeifPlan {
        source: HeifSource::Thumbnail { item: t.item },
        width: t.shown_width,
        height: t.shown_height,
        estimated_peak_bytes: estimate_peak(
            source_bytes,
            padded(u64::from(t.width)).saturating_mul(padded(u64::from(t.height))),
            t.pixels(),
            t.chroma,
            false,
            PixelLayout::Rgb8,
            true,
        ),
        orientation: Orientation::NoTransforms,
        has_alpha: false,
    }
}

/// Refuses the primary picture when its HEVC parameter sets code larger frames than the plan
/// paid for.
///
/// The plan sizes every colour frame (a grid tile, or the whole picture) from the container's
/// `ispe`, padded to whole coding tree blocks, and the alpha frames together as one more plane of
/// `coded_pixels`. The parameter sets are a separate statement and size the decoder's buffers.
fn check_primary_frames(
    path: &Path,
    ctx: &Context<'_>,
    primary: u32,
    info: &heic_rs::ImageInfo,
    coded_pixels: u64,
) -> Result<(), ErrorBody> {
    let whole = (info.coded_width, info.coded_height);
    let frame = info.grid.map_or(whole, |g| (g.tile_width, g.tile_height));
    check_frames(path, ctx, &decoded_items(ctx, primary), frame, coded_pixels)?;
    if info.has_alpha
        && let Ok(Some(alpha)) = ctx.alpha_item(primary)
    {
        check_frames(path, ctx, &decoded_items(ctx, alpha), whole, coded_pixels)?;
    }
    Ok(())
}

/// The items the decoder codes to produce `item`: its grid tiles, or the item itself.
fn decoded_items(ctx: &Context<'_>, item: u32) -> Vec<u32> {
    match ctx.grid(item) {
        Ok(Some((_, tiles))) => tiles,
        _ => vec![item],
    }
}

/// Refuses `items` when one codes a frame larger than `frame` (padded to whole coding tree
/// blocks) or all of them together more than `budget` pixels. An item whose parameter sets
/// cannot be read is left for the decoder to refuse.
fn check_frames(
    path: &Path,
    ctx: &Context<'_>,
    items: &[u32],
    frame: (u32, u32),
    budget: u64,
) -> Result<(), ErrorBody> {
    let (max_w, max_h) = (padded(u64::from(frame.0)), padded(u64::from(frame.1)));
    let mut total = 0u64;
    for &item in items {
        let Some((w, h)) = item_coded_size(ctx, item) else {
            continue;
        };
        total = total.saturating_add(u64::from(w) * u64::from(h));
        if u64::from(w) > max_w || u64::from(h) > max_h || total > budget {
            return Err(coded_size_refused(path, (w, h), frame));
        }
    }
    Ok(())
}

/// The coded size `item`'s parameter sets make the decoder allocate.
fn item_coded_size(ctx: &Context<'_>, item: u32) -> Option<(u32, u32)> {
    let props = ctx.props(item).ok()?;
    heif_guard::coded_size(&props.hvcc.as_ref()?.parameter_sets())
}

/// Decodes the item `plan` chose. The returned picture still needs `plan.orientation`.
pub(crate) fn decode_heif(
    path: &Path,
    bytes: &[u8],
    plan: &HeifPlan,
) -> Result<DynamicImage, ErrorBody> {
    let pixel_limit = u64::from(super::thumb_probe::MAX_IMAGE_DIMENSION).pow(2);
    match plan.source {
        HeifSource::Primary {
            transform_at_full_size,
        } => {
            let layout = if plan.has_alpha {
                PixelLayout::Rgba8
            } else {
                PixelLayout::Rgb8
            };
            let options = DecodeOptions::default()
                .with_layout(layout)
                .with_max_pixels(Some(pixel_limit))
                .with_transforms(false)
                .with_alpha(plan.has_alpha)
                .with_threads(Some(1));
            let mut decoded =
                heic_rs::decode(bytes, &options).map_err(|err| heif_error(path, &err))?;
            if transform_at_full_size {
                let ctx = Context::open(bytes).map_err(|err| heif_error(path, &err))?;
                let props = ctx
                    .props(ctx.meta.primary)
                    .map_err(|err| heif_error(path, &err))?;
                decoded =
                    heic_rs::transform::apply_all(decoded, &shown_transforms(&props.transforms))
                        .map_err(|err| heif_error(path, &err))?;
            }
            into_dynamic(path, decoded)
        }
        HeifSource::Thumbnail { item } => decode_thumbnail_item(path, bytes, item, pixel_limit),
    }
}

/// A `thmb`-linked HEVC item and its sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThumbItem {
    item: u32,
    width: u32,
    height: u32,
    shown_width: u32,
    shown_height: u32,
    chroma: ChromaFormat,
}

impl ThumbItem {
    /// Coded pixels.
    fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Lists the primary picture's single-picture HEVC thumbnails, smallest first.
///
/// A thumbnail whose parameter sets code a larger picture than its `ispe` (padded to whole
/// coding tree blocks) declares, or that cannot be read that far, is treated as absent.
fn thumbnail_items(ctx: &Context<'_>, primary: u32) -> Vec<ThumbItem> {
    let mut out = Vec::new();
    for item in sources(&ctx.meta.refs, primary, RefKind::Thmb) {
        let Some(info) = ctx.meta.item(item) else {
            continue;
        };
        if !info.is_hevc() {
            continue;
        }
        let Ok(props) = ctx.props(item) else {
            continue;
        };
        let Ok((width, height)) = ctx.coded_size(item, &props) else {
            continue;
        };
        let pixels = u64::from(width) * u64::from(height);
        if width == 0 || height == 0 || pixels > MAX_THUMBNAIL_PIXELS {
            continue;
        }
        let codes_more = |(w, h): (u32, u32)| {
            u64::from(w) > padded(u64::from(width)) || u64::from(h) > padded(u64::from(height))
        };
        if item_coded_size(ctx, item).is_none_or(codes_more) {
            continue;
        }
        let Some(chroma) = props
            .hvcc
            .as_ref()
            .and_then(|h| ChromaFormat::from_idc(h.chroma_format))
        else {
            continue;
        };
        let Ok((shown_width, shown_height)) =
            heic_rs::transform::transformed_size(width, height, &props.transforms)
        else {
            continue;
        };
        out.push(ThumbItem {
            item,
            width,
            height,
            shown_width,
            shown_height,
            chroma,
        });
    }
    out.sort_by_key(|t| u64::from(t.width) * u64::from(t.height));
    out
}

/// Decodes one thumbnail item with its own transforms applied (it is small, so at full size).
fn decode_thumbnail_item(
    path: &Path,
    bytes: &[u8],
    item: u32,
    pixel_limit: u64,
) -> Result<DynamicImage, ErrorBody> {
    let ctx = Context::open(bytes).map_err(|err| heif_error(path, &err))?;
    let props = ctx.props(item).map_err(|err| heif_error(path, &err))?;
    let hvcc = props
        .hvcc
        .as_ref()
        .ok_or_else(|| heif_error(path, &heic_rs::Error::MissingBox("hvcC")))?;
    // [`thumbnail_items`] already held the parameter sets' coded size to the item's `ispe`.
    let params = hvcc.parameter_sets();
    let data = ctx.item_data(item).map_err(|err| heif_error(path, &err))?;
    let nals = hvcc
        .split_nals(&data)
        .map_err(|err| heif_error(path, &err))?;
    let signal = heic_rs::hevc::video_signal(&params).map_err(|err| heif_error(path, &err))?;
    let frame =
        heic_rs::hevc::decode_still(&params, &nals).map_err(|err| heif_error(path, &err))?;
    let nclx = heic_rs::decode::pick_nclx(props.nclx, signal);
    let rgb = heic_rs::color::convert(&frame, None, nclx, PixelLayout::Rgb8, pixel_limit, None)
        .map_err(|err| heif_error(path, &err))?;
    drop(frame);
    let shown = heic_rs::transform::apply_all(rgb, &shown_transforms(&props.transforms))
        .map_err(|err| heif_error(path, &err))?;
    into_dynamic(path, shown)
}

/// Wraps decoded pixels in a [`DynamicImage`] without copying them.
fn into_dynamic(path: &Path, img: heic_rs::Image) -> Result<DynamicImage, ErrorBody> {
    let (w, h) = (img.width, img.height);
    let wrapped = match img.layout {
        PixelLayout::Rgb8 => RgbImage::from_raw(w, h, img.data).map(DynamicImage::ImageRgb8),
        PixelLayout::Rgba8 => RgbaImage::from_raw(w, h, img.data).map(DynamicImage::ImageRgba8),
        PixelLayout::Gray8 => GrayImage::from_raw(w, h, img.data).map(DynamicImage::ImageLuma8),
        _ => None,
    };
    wrapped.ok_or_else(|| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!(
                "The HEIC decoder returned an unexpected pixel buffer for {}.",
                path.display()
            ),
        )
    })
}

/// Rounds a plane dimension up to whole coding tree blocks.
fn padded(dim: u64) -> u64 {
    dim.div_ceil(HEVC_CTB).saturating_mul(HEVC_CTB)
}

/// Predicted peak heap for one decode: the file, the decoded YCbCr planes (16-bit samples), the
/// optional alpha plane, the RGB output, and one more output-sized buffer when the decoder applies
/// transforms itself.
fn estimate_peak(
    source_bytes: u64,
    coded_pixels: u64,
    output_pixels: u64,
    chroma: ChromaFormat,
    has_alpha: bool,
    layout: PixelLayout,
    transform_at_full_size: bool,
) -> u64 {
    // Samples per pixel in tenths: luma 10 plus chroma.
    let samples_x10: u64 = match chroma {
        ChromaFormat::Monochrome => 10,
        ChromaFormat::Yuv420 => 15,
        ChromaFormat::Yuv422 => 20,
        ChromaFormat::Yuv444 => 30,
    } + if has_alpha { 10 } else { 0 };
    let planes = coded_pixels.saturating_mul(samples_x10).saturating_mul(2) / 10;
    let output = output_pixels.saturating_mul(layout.bytes_per_pixel() as u64);
    let transform_copy = if transform_at_full_size { output } else { 0 };
    source_bytes
        .saturating_add(planes)
        .saturating_add(output)
        .saturating_add(transform_copy)
        .saturating_add(HEIF_FIXED_OVERHEAD_BYTES)
}

/// `transforms` as `heic-rs` 0.1.5 parsed them, with the two mirror axes exchanged so they mean
/// what libheif and Apple's decoder show (see the module docs).
pub(crate) fn shown_transforms(transforms: &[Transform]) -> Vec<Transform> {
    transforms
        .iter()
        .map(|t| match t {
            Transform::Mirror(heic_rs::Mirror::LeftRight) => {
                Transform::Mirror(heic_rs::Mirror::TopBottom)
            }
            Transform::Mirror(heic_rs::Mirror::TopBottom) => {
                Transform::Mirror(heic_rs::Mirror::LeftRight)
            }
            other => *other,
        })
        .collect()
}

/// The single orientation that applies `transforms` (rotations counter-clockwise and mirrors, in
/// property order) in one step.
pub(crate) fn orientation_of(transforms: &[Transform]) -> Orientation {
    // Apply the sequence to a 3x2 picture of distinct values and find the orientation that gives
    // the same result: every one of the eight orientations moves those six pixels differently.
    let pattern: ImageBuffer<image::Luma<u8>, Vec<u8>> = ImageBuffer::from_fn(3, 2, |x, y| {
        image::Luma([u8::try_from(y * 3 + x).unwrap_or(0)])
    });
    let mut expected = DynamicImage::ImageLuma8(pattern.clone());
    for t in transforms {
        expected = match t {
            Transform::Rotate(r) => match r {
                heic_rs::Rotation::None => expected,
                heic_rs::Rotation::Ccw90 => expected.rotate270(),
                heic_rs::Rotation::Ccw180 => expected.rotate180(),
                heic_rs::Rotation::Ccw270 => expected.rotate90(),
            },
            Transform::Mirror(heic_rs::Mirror::LeftRight) => expected.fliph(),
            Transform::Mirror(heic_rs::Mirror::TopBottom) => expected.flipv(),
            Transform::Crop(_) => expected,
        };
    }
    const ALL: [Orientation; 8] = [
        Orientation::NoTransforms,
        Orientation::Rotate90,
        Orientation::Rotate180,
        Orientation::Rotate270,
        Orientation::FlipHorizontal,
        Orientation::FlipVertical,
        Orientation::Rotate90FlipH,
        Orientation::Rotate270FlipH,
    ];
    for candidate in ALL {
        let mut img = DynamicImage::ImageLuma8(pattern.clone());
        img.apply_orientation(candidate);
        if img.as_bytes() == expected.as_bytes()
            && img.width() == expected.width()
            && img.height() == expected.height()
        {
            return candidate;
        }
    }
    Orientation::NoTransforms
}

fn heif_error(path: &Path, err: &heic_rs::Error) -> ErrorBody {
    match err {
        heic_rs::Error::Unsupported(what) => ErrorBody::new(
            ErrorCode::Unsupported,
            format!(
                "{} uses a HEIF feature the built-in decoder does not support ({what}).",
                path.display()
            ),
        )
        .with_hint("Open or download the original picture instead.")
        .with_details(json!({ "reason": "unsupported_feature", "format": "HEIF" })),
        heic_rs::Error::PixelLimit { pixels, max_pixels } => ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{} declares {pixels} pixels, more than the {max_pixels} a thumbnail may decode.",
                path.display()
            ),
        )
        .with_hint("Open or download the original picture instead.")
        .with_details(json!({ "reason": "too_large", "format": "HEIF" })),
        other => ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot decode {}: {other}.", path.display()),
        )
        .with_hint("The file may be truncated, corrupted, or not a HEIC/HEIF picture."),
    }
}

/// The refusal for a file over [`heif_guard`]'s structural limits.
fn structure_refused(path: &Path, refusal: HeifRefusal) -> ErrorBody {
    malformed_heif(format!(
        "{}: the picture {}.",
        path.display(),
        refusal.describe()
    ))
}

/// The refusal for parameter sets that code a larger frame than the container declares.
fn coded_size_refused(path: &Path, coded: (u32, u32), declared: (u32, u32)) -> ErrorBody {
    malformed_heif(format!(
        "{}: the picture codes {}x{} frames where its container declares {}x{}.",
        path.display(),
        coded.0,
        coded.1,
        declared.0,
        declared.1
    ))
}

fn malformed_heif(message: String) -> ErrorBody {
    ErrorBody::new(ErrorCode::Failed, message)
        .with_hint(
            "The file may be corrupted or built to waste memory; open or download the original instead.",
        )
        .with_details(json!({ "reason": "malformed", "format": "HEIF" }))
}

fn too_large_heif(path: &Path, info: &heic_rs::ImageInfo, estimate: u64) -> ErrorBody {
    let est_mib = estimate / (1024 * 1024);
    let limit_mib = MAX_IMAGE_DECODE_BYTES / (1024 * 1024);
    ErrorBody::new(
        ErrorCode::Failed,
        format!(
            "{} ({}x{} HEIF) would need about {est_mib} MiB to decode, exceeding the {limit_mib} MiB thumbnail limit, and carries no thumbnail item.",
            path.display(),
            info.width,
            info.height
        ),
    )
    .with_hint("Open or download the original picture instead.")
    .with_details(json!({
        "reason": "too_large",
        "width": info.width,
        "height": info.height,
        "format": "HEIF",
        "estimated_bytes": estimate,
        "limit_bytes": MAX_IMAGE_DECODE_BYTES,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use heic_rs::{Mirror, Rotation};

    use super::*;

    #[test]
    fn recognises_hevc_heif_brands_only() {
        let ftyp = |major: &[u8; 4], compat: &[&[u8; 4]]| {
            let mut out = Vec::new();
            let size = 16 + 4 * compat.len();
            out.extend_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
            out.extend_from_slice(b"ftyp");
            out.extend_from_slice(major);
            out.extend_from_slice(&[0, 0, 0, 0]);
            for c in compat {
                out.extend_from_slice(*c);
            }
            out
        };
        assert!(is_heif_prefix(&ftyp(b"heic", &[b"mif1", b"heic"])));
        assert!(is_heif_prefix(&ftyp(b"heix", &[])));
        assert!(is_heif_prefix(&ftyp(b"mif1", &[b"mif1", b"heic", b"miaf"])));
        assert!(!is_heif_prefix(&ftyp(
            b"mif1",
            &[b"mif1", b"avif", b"miaf"]
        )));
        assert!(!is_heif_prefix(&ftyp(b"avif", &[b"mif1", b"avif"])));
        assert!(!is_heif_prefix(&ftyp(b"crx ", &[b"crx ", b"isom"])));
        assert!(!is_heif_prefix(&ftyp(b"isom", &[b"isom", b"mp41"])));
        assert!(!is_heif_prefix(b"\xFF\xD8\xFF\xE0"));
        assert!(!is_heif_prefix(b"\0\0\0\x18ftyp"));
    }

    #[test]
    fn orientation_matches_rotate_and_mirror_sequences() {
        let r = |r| Transform::Rotate(r);
        let m = |m| Transform::Mirror(m);
        assert_eq!(orientation_of(&[]), Orientation::NoTransforms);
        // irot is counter-clockwise: 90 CCW is EXIF 8 (Rotate270 clockwise).
        assert_eq!(
            orientation_of(&[r(Rotation::Ccw90)]),
            Orientation::Rotate270
        );
        assert_eq!(
            orientation_of(&[r(Rotation::Ccw270)]),
            Orientation::Rotate90
        );
        assert_eq!(
            orientation_of(&[r(Rotation::Ccw180)]),
            Orientation::Rotate180
        );
        assert_eq!(
            orientation_of(&[m(Mirror::LeftRight)]),
            Orientation::FlipHorizontal
        );
        assert_eq!(
            orientation_of(&[m(Mirror::TopBottom)]),
            Orientation::FlipVertical
        );
        // Order matters: rotating then mirroring differs from mirroring then rotating.
        let a = orientation_of(&[r(Rotation::Ccw90), m(Mirror::LeftRight)]);
        let b = orientation_of(&[m(Mirror::LeftRight), r(Rotation::Ccw90)]);
        assert_ne!(a, b);
        assert!(matches!(
            a,
            Orientation::Rotate90FlipH | Orientation::Rotate270FlipH
        ));
    }

    #[test]
    fn covers_target_uses_short_side_for_cover_and_long_side_for_contain() {
        assert!(covers_target(320, 240, 128, ThumbFit::Cover));
        assert!(!covers_target(320, 240, 256, ThumbFit::Cover));
        assert!(covers_target(320, 240, 256, ThumbFit::Contain));
        assert!(!covers_target(320, 240, 512, ThumbFit::Contain));
    }

    #[test]
    fn estimate_counts_planes_output_and_file() {
        // 12.6 MP coded 8-bit 4:2:0 grid -> 3 B/px planes + 3 B/px RGB, about 71 MiB as measured.
        let est = estimate_peak(
            3_500_000,
            12_582_912,
            12_192_768,
            ChromaFormat::Yuv420,
            false,
            PixelLayout::Rgb8,
            false,
        );
        let mib = est / (1024 * 1024);
        assert!((72..=82).contains(&mib), "{mib} MiB");
        let with_crop = estimate_peak(
            3_500_000,
            12_582_912,
            12_192_768,
            ChromaFormat::Yuv420,
            false,
            PixelLayout::Rgb8,
            true,
        );
        assert!(with_crop > est);
    }

    const GRID_THUMB: &[u8] =
        include_bytes!("../../tests/fixtures/pictures/quadrants-grid-thumb.heic");

    #[test]
    fn plan_uses_the_thumbnail_only_when_it_covers_the_target() {
        let path = Path::new("/home/me/grid.heic");
        // The 128x96 thumbnail covers a 96 cover thumbnail and a 128 contain one.
        for (size, fit) in [(96, ThumbFit::Cover), (128, ThumbFit::Contain)] {
            let plan = plan_heif(path, GRID_THUMB, size, fit).unwrap();
            assert!(
                matches!(plan.source, HeifSource::Thumbnail { .. }),
                "{size} {fit:?}: {plan:?}"
            );
            assert_eq!((plan.width, plan.height), (128, 96));
        }
        // Anything larger decodes the 256x192 grid.
        let plan = plan_heif(path, GRID_THUMB, 256, ThumbFit::Contain).unwrap();
        assert_eq!(
            plan.source,
            HeifSource::Primary {
                transform_at_full_size: false
            }
        );
        assert_eq!((plan.width, plan.height), (256, 192));
        let img = decode_heif(path, GRID_THUMB, &plan).unwrap();
        assert_eq!((img.width(), img.height()), (256, 192));
    }

    const ALPHA_THUMB: &[u8] = include_bytes!("../../tests/fixtures/pictures/alpha-thumb.heic");

    #[test]
    fn a_transparent_picture_is_decoded_rather_than_its_opaque_thumbnail() {
        let path = Path::new("/home/me/alpha.heic");
        // The 64x48 thumbnail covers both requests, but is decoded without alpha.
        for (size, fit) in [(48, ThumbFit::Cover), (64, ThumbFit::Contain)] {
            let plan = plan_heif(path, ALPHA_THUMB, size, fit).unwrap();
            assert_eq!(
                plan.source,
                HeifSource::Primary {
                    transform_at_full_size: false
                },
                "{size} {fit:?}"
            );
            assert!(plan.has_alpha);
            let img = decode_heif(path, ALPHA_THUMB, &plan).unwrap();
            assert!(img.color().has_alpha());
        }
    }

    fn thumb(width: u32, height: u32, shown: (u32, u32)) -> ThumbItem {
        ThumbItem {
            item: width,
            width,
            height,
            shown_width: shown.0,
            shown_height: shown.1,
            chroma: ChromaFormat::Yuv420,
        }
    }

    const BIG_OPAQUE: PrimaryFacts = PrimaryFacts {
        pixels: 4000 * 3000,
        fits: true,
        has_alpha: false,
    };

    #[test]
    fn thumbnails_cover_the_target_by_their_shown_size() {
        let contain = |thumbs, primary| choose_source(thumbs, primary, 128, ThumbFit::Contain);
        // Cropped by `clap` to 100x75, a 320x240 thumbnail no longer covers 128.
        let cropped = [thumb(320, 240, (100, 75))];
        assert_eq!(contain(&cropped, BIG_OPAQUE), Choice::Primary);
        let whole = [thumb(320, 240, (320, 240))];
        assert_eq!(contain(&whole, BIG_OPAQUE), Choice::Thumbnail(&whole[0]));
        // The smallest covering thumbnail wins, and none that is not smaller than the picture.
        let two = [thumb(160, 120, (160, 120)), thumb(320, 240, (320, 240))];
        assert_eq!(contain(&two, BIG_OPAQUE), Choice::Thumbnail(&two[0]));
        let small = PrimaryFacts {
            pixels: 320 * 240,
            ..BIG_OPAQUE
        };
        assert_eq!(contain(&whole, small), Choice::Primary);
    }

    #[test]
    fn transparency_wins_unless_the_picture_is_too_large() {
        let thumbs = [thumb(160, 120, (160, 120)), thumb(320, 240, (320, 240))];
        let alpha = PrimaryFacts {
            has_alpha: true,
            ..BIG_OPAQUE
        };
        let pick = |primary, size| choose_source(&thumbs, primary, size, ThumbFit::Contain);
        assert_eq!(pick(alpha, 128), Choice::Primary);
        // Too large to decode: a covering thumbnail, else the largest, else nothing.
        let huge = PrimaryFacts {
            fits: false,
            ..alpha
        };
        assert_eq!(pick(huge, 128), Choice::Thumbnail(&thumbs[0]));
        assert_eq!(pick(huge, 1024), Choice::Thumbnail(&thumbs[1]));
        assert_eq!(
            choose_source(&[], huge, 128, ThumbFit::Contain),
            Choice::TooLarge
        );
    }

    #[test]
    fn thumbnails_over_the_decode_cap_are_not_considered() {
        let big = ThumbItem {
            chroma: ChromaFormat::Yuv444,
            ..thumb(4096, 4096, (4096, 4096))
        };
        let small = thumb(320, 240, (320, 240));
        let estimate = thumbnail_plan(0, &big).estimated_peak_bytes;
        assert!(estimate < MAX_IMAGE_DECODE_BYTES);
        assert_eq!(affordable_thumbnails(vec![small, big], 0), vec![small, big]);
        // The file is part of the estimate: in a large enough file the same thumbnail is over.
        let source = MAX_IMAGE_DECODE_BYTES - estimate + 1;
        assert_eq!(affordable_thumbnails(vec![small, big], source), vec![small]);
    }

    #[test]
    fn the_sps_reader_agrees_with_real_encoder_output() {
        let ten_bit: &[u8] =
            include_bytes!("../../tests/fixtures/pictures/quadrants-10bit-444.heic");
        let alpha: &[u8] = include_bytes!("../../tests/fixtures/pictures/alpha.heic");
        for (file, frame) in [
            (GRID_THUMB, (128, 128)),
            (alpha, (128, 96)),
            (ten_bit, (128, 96)),
        ] {
            let ctx = Context::open(file).unwrap();
            let primary = ctx.meta.primary;
            for item in decoded_items(&ctx, primary) {
                assert_eq!(item_coded_size(&ctx, item), Some(frame));
            }
            if let Some(alpha) = ctx.alpha_item(primary).unwrap() {
                assert_eq!(item_coded_size(&ctx, alpha), Some(frame));
            }
            for t in thumbnail_items(&ctx, primary) {
                let coded = item_coded_size(&ctx, t.item).unwrap();
                assert!(coded.0 >= t.width && coded.1 >= t.height, "{coded:?} {t:?}");
            }
        }
    }

    #[test]
    fn mirror_axes_are_read_the_way_libheif_writes_them() {
        let read = [
            Transform::Mirror(Mirror::LeftRight),
            Transform::Rotate(Rotation::Ccw90),
            Transform::Mirror(Mirror::TopBottom),
        ];
        assert_eq!(
            shown_transforms(&read),
            vec![
                Transform::Mirror(Mirror::TopBottom),
                Transform::Rotate(Rotation::Ccw90),
                Transform::Mirror(Mirror::LeftRight),
            ]
        );
    }

    #[test]
    fn garbage_and_truncated_files_fail_cleanly() {
        let path = Path::new("/home/me/Pictures/broken.heic");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&24u32.to_be_bytes());
        bytes.extend_from_slice(b"ftypheic\0\0\0\0mif1heic");
        assert!(plan_heif(path, &bytes, 256, ThumbFit::Contain).is_err());
        assert!(plan_heif(path, b"", 256, ThumbFit::Contain).is_err());
        assert!(plan_heif(path, &[0xFF; 64], 256, ThumbFit::Contain).is_err());
    }
}
