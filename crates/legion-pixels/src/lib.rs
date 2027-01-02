//! Decodes pictures, resizes them and encodes them as thumbnails.
//!
//! These loops touch every pixel, so an unoptimised build spends seconds where an optimised one
//! spends milliseconds. In a crate of their own they are optimised in every profile (see the root
//! `Cargo.toml`), including the decoders and encoders of `image`, which are generic and therefore
//! compiled here. A caller that names one of them itself compiles it again, without optimisation.

use std::borrow::Cow;
use std::fmt;
use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::error::DecodingError;
use image::metadata::Orientation;
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageError, ImageFormat, ImageReader,
    ImageResult, Limits, imageops,
};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::{JpegDecoder, JpegScale};

const JPEG_QUALITY: u8 = 82;

/// How a picture is fitted into a square.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Keep the aspect ratio so that all of the picture fits inside.
    Contain,
    /// Scale and crop around the centre so that the picture fills the square.
    Cover,
}

/// An encoded thumbnail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Encoded {
    /// `image/png` when a pixel is transparent, else `image/jpeg`.
    pub mime: &'static str,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The file's bytes.
    pub bytes: Vec<u8>,
}

/// The encoder refused a picture.
#[derive(Debug)]
pub struct EncodeFailed {
    format: &'static str,
    error: image::ImageError,
}

impl fmt::Display for EncodeFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Encoding {} thumbnail failed: {}.",
            self.format, self.error
        )
    }
}

impl std::error::Error for EncodeFailed {}

/// Opens `bytes` as a picture in `format` and reads its header; no pixel is decoded yet.
pub fn open(
    bytes: Cow<'_, [u8]>,
    format: ImageFormat,
    limits: Limits,
) -> ImageResult<Box<dyn ImageDecoder + '_>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    Ok(Box::new(reader.into_decoder()?))
}

/// Like [`open`] for a thumbnail of `target_size`: a JPEG photo much larger than that is opened at a
/// half, a quarter or an eighth of its size, which decodes faster and in less memory.
///
/// Also returns the size of the whole picture, which the decoder's own may be a fraction of.
pub fn open_for_thumbnail(
    bytes: Cow<'_, [u8]>,
    format: ImageFormat,
    limits: Limits,
    target_size: u32,
) -> ImageResult<(Box<dyn ImageDecoder + '_>, (u32, u32))> {
    if format == ImageFormat::Jpeg
        && let Some(shape) = ReducedShape::of(&bytes, &limits, target_size)
    {
        let whole = shape.whole;
        return Ok((Box::new(ReducedJpeg { bytes, shape }), whole));
    }
    let decoder = open(bytes, format, limits)?;
    let whole = decoder.dimensions();
    Ok((decoder, whole))
}

/// A JPEG picture that is decoded at a fraction of its size.
struct ReducedJpeg<'a> {
    bytes: Cow<'a, [u8]>,
    shape: ReducedShape,
}

struct ReducedShape {
    options: DecoderOptions,
    scale: JpegScale,
    whole: (u32, u32),
    reduced: (u32, u32),
    color: ColorType,
    orientation: Orientation,
}

impl ReducedShape {
    /// `None` when the picture is best decoded whole, or when its header cannot be read: [`open`]
    /// then says what is wrong with it.
    fn of(bytes: &[u8], limits: &Limits, target_size: u32) -> Option<ReducedShape> {
        let most = |limit: Option<u32>| limit.map_or(usize::MAX, |limit| limit as usize);
        let options = DecoderOptions::default()
            .set_strict_mode(false)
            .set_max_width(most(limits.max_image_width))
            .set_max_height(most(limits.max_image_height));
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        decoder.decode_headers().ok()?;
        let (color, out) = match decoder.input_colorspace()? {
            ColorSpace::YCbCr => (ColorType::Rgb8, ColorSpace::RGB),
            ColorSpace::Luma => (ColorType::L8, ColorSpace::Luma),
            _ => return None,
        };
        let size = |(w, h): (usize, usize)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?));
        let whole = size(decoder.dimensions()?)?;
        // What is left is at least twice the thumbnail, so that `resize` still averages.
        let times = whole.0.min(whole.1) / target_size.max(1);
        let scale = match times {
            16.. => JpegScale::Eighth,
            8.. => JpegScale::Quarter,
            4.. => JpegScale::Half,
            _ => return None,
        };
        Some(ReducedShape {
            options: options.jpeg_set_out_colorspace(out),
            scale,
            whole,
            reduced: size(decoder.scaled_dimensions(scale)?)?,
            color,
            orientation: decoder
                .exif()
                .and_then(|exif| Orientation::from_exif_chunk(exif))
                .unwrap_or(Orientation::NoTransforms),
        })
    }
}

impl ImageDecoder for ReducedJpeg<'_> {
    fn dimensions(&self) -> (u32, u32) {
        self.shape.reduced
    }

    fn color_type(&self) -> ColorType {
        self.shape.color
    }

    fn orientation(&mut self) -> ImageResult<Orientation> {
        Ok(self.shape.orientation)
    }

    fn read_image(self, buf: &mut [u8]) -> ImageResult<()> {
        JpegDecoder::new_with_options(ZCursor::new(&self.bytes[..]), self.shape.options)
            .decode_scaled_into(self.shape.scale, buf)
            .map_err(|error| {
                ImageError::Decoding(DecodingError::new(ImageFormat::Jpeg.into(), error))
            })
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}

/// Decodes the pixels of the picture `decoder` was opened on.
pub fn decode(decoder: Box<dyn ImageDecoder + '_>) -> ImageResult<DynamicImage> {
    DynamicImage::from_decoder(decoder)
}

/// Resizes `img` for a square `target_size x target_size` thumbnail using strictly bounded integer
/// paths whose scratch memory depends ONLY on `target_size` (never `source_width * target_size`).
///
/// - For `Cover`, ALWAYS center-crops to a square view `(crop_x, crop_y, side, side)` first with
///   zero copy so wide/tall strips (such as `20000x200` or `1x20000`) never allocate buffers
///   proportional to the long axis.
/// - For `>= 2x` downscales, uses the cache-friendly row-major integer box downscaler (8-bit) or
///   `imageops::thumbnail` on the crop view (16-bit / `LumaA8`).
/// - For `< 2x` downscales or upscales, uses a bounded integer bilinear resampler directly from
///   the source/crop slice into the `dst_w x dst_h` output buffer (`<= 2 MiB`).
pub fn resize(img: &DynamicImage, target_size: u32, fit: Fit) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    match fit {
        Fit::Contain => {
            if w <= target_size && h <= target_size {
                return img.clone();
            }
            let (dw, dh) = contain_dimensions(w, h, target_size, target_size);
            if w >= dw.saturating_mul(2) || h >= dh.saturating_mul(2) {
                fast_box_thumbnail(img, 0, 0, w, h, dw, dh)
                    .unwrap_or_else(|| thumbnail_crop_rect(img, 0, 0, w, h, dw, dh))
            } else {
                bilinear_resize_rect(img, 0, 0, w, h, dw, dh)
            }
        }
        Fit::Cover => {
            let side = w.min(h);
            let x = (w - side) / 2;
            let y = (h - side) / 2;
            if side == target_size {
                crop_copy_rect(img, x, y, side, side)
            } else if side >= target_size.saturating_mul(2) {
                fast_box_thumbnail(img, x, y, side, side, target_size, target_size).unwrap_or_else(
                    || thumbnail_crop_rect(img, x, y, side, side, target_size, target_size),
                )
            } else {
                bilinear_resize_rect(img, x, y, side, side, target_size, target_size)
            }
        }
    }
}

fn contain_dimensions(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let wratio = f64::from(max_w) / f64::from(width);
    let hratio = f64::from(max_h) / f64::from(height);
    let ratio = f64::min(wratio, hratio);
    let nw = ((f64::from(width) * ratio).round() as u32).max(1);
    let nh = ((f64::from(height) * ratio).round() as u32).max(1);
    (nw, nh)
}

fn fast_box_thumbnail(
    img: &DynamicImage,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<DynamicImage> {
    match img {
        DynamicImage::ImageRgb8(buf) => {
            let raw = box_downscale_8bit::<3>(
                buf.as_raw(),
                buf.width() as usize,
                crop_x as usize,
                crop_y as usize,
                crop_w as usize,
                crop_h as usize,
                dst_w as usize,
                dst_h as usize,
            );
            image::RgbImage::from_raw(dst_w, dst_h, raw).map(DynamicImage::ImageRgb8)
        }
        DynamicImage::ImageRgba8(buf) => {
            let raw = box_downscale_8bit::<4>(
                buf.as_raw(),
                buf.width() as usize,
                crop_x as usize,
                crop_y as usize,
                crop_w as usize,
                crop_h as usize,
                dst_w as usize,
                dst_h as usize,
            );
            image::RgbaImage::from_raw(dst_w, dst_h, raw).map(DynamicImage::ImageRgba8)
        }
        DynamicImage::ImageLuma8(buf) => {
            let raw = box_downscale_8bit::<1>(
                buf.as_raw(),
                buf.width() as usize,
                crop_x as usize,
                crop_y as usize,
                crop_w as usize,
                crop_h as usize,
                dst_w as usize,
                dst_h as usize,
            );
            image::GrayImage::from_raw(dst_w, dst_h, raw).map(DynamicImage::ImageLuma8)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn box_downscale_8bit<const C: usize>(
    src: &[u8],
    src_w: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let row_stride = src_w * C;
    let mut out = vec![0u8; dst_w * dst_h * C];

    let mut x_bounds = Vec::with_capacity(dst_w);
    let mut max_x_span = 1usize;
    for ox in 0..dst_w {
        let x0 = crop_x + ox * crop_w / dst_w;
        let x1 = (crop_x + (ox + 1) * crop_w / dst_w)
            .max(x0 + 1)
            .min(crop_x + crop_w);
        let span = x1 - x0;
        max_x_span = max_x_span.max(span);
        x_bounds.push((x0 * C, x1 * C, span));
    }

    let max_y_span = crop_h.div_ceil(dst_h).max(1);
    let use_u32 = max_x_span
        .checked_mul(max_y_span)
        .is_some_and(|px| px <= 16_000_000);

    if use_u32 {
        let mut col_sums = vec![[0u32; C]; dst_w];
        for oy in 0..dst_h {
            let y0 = crop_y + oy * crop_h / dst_h;
            let y1 = (crop_y + (oy + 1) * crop_h / dst_h)
                .max(y0 + 1)
                .min(crop_y + crop_h);
            let y_count = (y1 - y0) as u32;
            col_sums.fill([0u32; C]);

            for y in y0..y1 {
                let row = &src[y * row_stride..(y + 1) * row_stride];
                for (acc, &(bx0, bx1, _)) in col_sums.iter_mut().zip(x_bounds.iter()) {
                    let mut local = [0u32; C];
                    for px in row[bx0..bx1].as_chunks::<C>().0 {
                        for ch in 0..C {
                            local[ch] += u32::from(px[ch]);
                        }
                    }
                    for ch in 0..C {
                        acc[ch] += local[ch];
                    }
                }
            }

            let out_row = &mut out[oy * dst_w * C..(oy + 1) * dst_w * C];
            for (dst_px, (acc, &(_, _, x_span))) in out_row
                .as_chunks_mut::<C>()
                .0
                .iter_mut()
                .zip(col_sums.iter().zip(x_bounds.iter()))
            {
                let count = (x_span as u32) * y_count;
                let half = count / 2;
                for ch in 0..C {
                    dst_px[ch] = ((acc[ch] + half) / count) as u8;
                }
            }
        }
    } else {
        let mut col_sums = vec![[0u64; C]; dst_w];
        for oy in 0..dst_h {
            let y0 = crop_y + oy * crop_h / dst_h;
            let y1 = (crop_y + (oy + 1) * crop_h / dst_h)
                .max(y0 + 1)
                .min(crop_y + crop_h);
            let y_count = (y1 - y0) as u64;
            col_sums.fill([0u64; C]);

            for y in y0..y1 {
                let row = &src[y * row_stride..(y + 1) * row_stride];
                for (acc, &(bx0, bx1, _)) in col_sums.iter_mut().zip(x_bounds.iter()) {
                    let mut local = [0u64; C];
                    for px in row[bx0..bx1].as_chunks::<C>().0 {
                        for ch in 0..C {
                            local[ch] += u64::from(px[ch]);
                        }
                    }
                    for ch in 0..C {
                        acc[ch] += local[ch];
                    }
                }
            }

            let out_row = &mut out[oy * dst_w * C..(oy + 1) * dst_w * C];
            for (dst_px, (acc, &(_, _, x_span))) in out_row
                .as_chunks_mut::<C>()
                .0
                .iter_mut()
                .zip(col_sums.iter().zip(x_bounds.iter()))
            {
                let count = (x_span as u64) * y_count;
                let half = count / 2;
                for ch in 0..C {
                    dst_px[ch] = ((acc[ch] + half) / count) as u8;
                }
            }
        }
    }

    out
}

fn thumbnail_crop_rect(
    img: &DynamicImage,
    x: u32,
    y: u32,
    crop_w: u32,
    crop_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> DynamicImage {
    match img {
        DynamicImage::ImageLuma8(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageLuma8(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageLumaA8(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageLumaA8(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageRgb8(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageRgb8(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageRgba8(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageRgba8(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageLuma16(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageLuma16(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageLumaA16(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageLumaA16(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageRgb16(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageRgb16(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        DynamicImage::ImageRgba16(buf) => {
            let view = imageops::crop_imm(buf, x, y, crop_w, crop_h);
            DynamicImage::ImageRgba16(imageops::thumbnail(&*view, dst_w, dst_h))
        }
        other => {
            let rgba = other.to_rgba8();
            let view = imageops::crop_imm(&rgba, x, y, crop_w, crop_h);
            DynamicImage::ImageRgba8(imageops::thumbnail(&*view, dst_w, dst_h))
        }
    }
}

fn crop_copy_rect(img: &DynamicImage, x: u32, y: u32, crop_w: u32, crop_h: u32) -> DynamicImage {
    match img {
        DynamicImage::ImageLuma8(buf) => {
            DynamicImage::ImageLuma8(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageLumaA8(buf) => {
            DynamicImage::ImageLumaA8(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageRgb8(buf) => {
            DynamicImage::ImageRgb8(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageRgba8(buf) => {
            DynamicImage::ImageRgba8(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageLuma16(buf) => {
            DynamicImage::ImageLuma16(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageLumaA16(buf) => {
            DynamicImage::ImageLumaA16(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageRgb16(buf) => {
            DynamicImage::ImageRgb16(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        DynamicImage::ImageRgba16(buf) => {
            DynamicImage::ImageRgba16(imageops::crop_imm(buf, x, y, crop_w, crop_h).to_image())
        }
        other => {
            let rgba = other.to_rgba8();
            DynamicImage::ImageRgba8(imageops::crop_imm(&rgba, x, y, crop_w, crop_h).to_image())
        }
    }
}

/// Bounded integer bilinear resampler from `(crop_x, crop_y, crop_w, crop_h)` to `dst_w x dst_h`.
///
/// Allocates only the `dst_w x dst_h` output buffer (`<= 2 MiB` at 512px) plus a 1D x-lookup
/// table of length `dst_w` (`<= 12 KiB`) — zero float buffers and zero memory scaling with source
/// dimensions.
fn bilinear_resize_rect(
    img: &DynamicImage,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> DynamicImage {
    let (cx, cy, cw, ch, dw, dh) = (
        crop_x as usize,
        crop_y as usize,
        crop_w as usize,
        crop_h as usize,
        dst_w as usize,
        dst_h as usize,
    );
    match img {
        DynamicImage::ImageLuma8(buf) => {
            let raw = bilinear_u8::<1>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageLuma8(
                image::GrayImage::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageLumaA8(buf) => {
            let raw = bilinear_u8::<2>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageLumaA8(
                image::GrayAlphaImage::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageRgb8(buf) => {
            let raw = bilinear_u8::<3>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageRgb8(
                image::RgbImage::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageRgba8(buf) => {
            let raw = bilinear_u8::<4>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageRgba8(
                image::RgbaImage::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageLuma16(buf) => {
            let raw = bilinear_u16::<1>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageLuma16(
                image::ImageBuffer::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageLumaA16(buf) => {
            let raw = bilinear_u16::<2>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageLumaA16(
                image::ImageBuffer::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageRgb16(buf) => {
            let raw = bilinear_u16::<3>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageRgb16(
                image::ImageBuffer::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        DynamicImage::ImageRgba16(buf) => {
            let raw = bilinear_u16::<4>(buf.as_raw(), buf.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageRgba16(
                image::ImageBuffer::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
        other => {
            let rgba = other.to_rgba8();
            let raw =
                bilinear_u8::<4>(rgba.as_raw(), rgba.width() as usize, cx, cy, cw, ch, dw, dh);
            DynamicImage::ImageRgba8(
                image::RgbaImage::from_raw(dst_w, dst_h, raw).unwrap_or_default(),
            )
        }
    }
}

fn bilinear_axis_sample(
    dst_idx: usize,
    crop_origin: usize,
    crop_len: usize,
    dst_len: usize,
) -> (usize, usize, u32, u32) {
    if crop_len <= 1 || dst_len <= 1 {
        let i = crop_origin;
        return (i, i, 256, 0);
    }
    let pos = ((dst_idx as f64 + 0.5) * (crop_len as f64) / (dst_len as f64) - 0.5)
        .clamp(0.0, (crop_len - 1) as f64);
    let i0 = pos.floor() as usize;
    let i1 = (i0 + 1).min(crop_len - 1);
    let w1 = ((pos - i0 as f64) * 256.0).round() as u32;
    let w0 = 256 - w1;
    (crop_origin + i0, crop_origin + i1, w0, w1)
}

#[allow(clippy::too_many_arguments)]
fn bilinear_u8<const C: usize>(
    src: &[u8],
    src_w: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let row_stride = src_w * C;
    let mut out = vec![0u8; dst_w * dst_h * C];
    let x_lut: Vec<(usize, usize, u32, u32)> = (0..dst_w)
        .map(|ox| {
            let (x0, x1, wx0, wx1) = bilinear_axis_sample(ox, crop_x, crop_w, dst_w);
            (x0 * C, x1 * C, wx0, wx1)
        })
        .collect();

    for oy in 0..dst_h {
        let (y0, y1, wy0, wy1) = bilinear_axis_sample(oy, crop_y, crop_h, dst_h);
        let r0 = &src[y0 * row_stride..(y0 + 1) * row_stride];
        let r1 = &src[y1 * row_stride..(y1 + 1) * row_stride];
        let out_row = &mut out[oy * dst_w * C..(oy + 1) * dst_w * C];
        for (dst_px, &(bx0, bx1, wx0, wx1)) in out_row.as_chunks_mut::<C>().0.iter_mut().zip(&x_lut)
        {
            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;
            for ch in 0..C {
                let sum = u32::from(r0[bx0 + ch]) * w00
                    + u32::from(r0[bx1 + ch]) * w10
                    + u32::from(r1[bx0 + ch]) * w01
                    + u32::from(r1[bx1 + ch]) * w11;
                dst_px[ch] = ((sum + 32_768) >> 16) as u8;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn bilinear_u16<const C: usize>(
    src: &[u16],
    src_w: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u16> {
    let row_stride = src_w * C;
    let mut out = vec![0u16; dst_w * dst_h * C];
    let x_lut: Vec<(usize, usize, u64, u64)> = (0..dst_w)
        .map(|ox| {
            let (x0, x1, wx0, wx1) = bilinear_axis_sample(ox, crop_x, crop_w, dst_w);
            (x0 * C, x1 * C, u64::from(wx0), u64::from(wx1))
        })
        .collect();

    for oy in 0..dst_h {
        let (y0, y1, wy0, wy1) = bilinear_axis_sample(oy, crop_y, crop_h, dst_h);
        let (wy0, wy1) = (u64::from(wy0), u64::from(wy1));
        let r0 = &src[y0 * row_stride..(y0 + 1) * row_stride];
        let r1 = &src[y1 * row_stride..(y1 + 1) * row_stride];
        let out_row = &mut out[oy * dst_w * C..(oy + 1) * dst_w * C];
        for (dst_px, &(bx0, bx1, wx0, wx1)) in out_row.as_chunks_mut::<C>().0.iter_mut().zip(&x_lut)
        {
            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;
            for ch in 0..C {
                let sum = u64::from(r0[bx0 + ch]) * w00
                    + u64::from(r0[bx1 + ch]) * w10
                    + u64::from(r1[bx0 + ch]) * w01
                    + u64::from(r1[bx1 + ch]) * w11;
                dst_px[ch] = ((sum + 32_768) >> 16) as u16;
            }
        }
    }
    out
}

/// Encodes a thumbnail: PNG when a pixel is transparent, else JPEG.
pub fn encode(img: &DynamicImage) -> Result<Encoded, EncodeFailed> {
    let (width, height) = (img.width(), img.height());
    let mut bytes = Vec::new();
    if img.color().has_alpha() {
        let owned;
        let rgba = match img.as_rgba8() {
            Some(existing) => existing,
            None => {
                owned = img.to_rgba8();
                &owned
            }
        };
        if rgba.pixels().any(|pixel| pixel.0[3] < 255) {
            PngEncoder::new(&mut bytes)
                .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
                .map_err(|error| EncodeFailed {
                    format: "PNG",
                    error,
                })?;
            return Ok(Encoded {
                mime: "image/png",
                width,
                height,
                bytes,
            });
        }
    }
    let owned;
    let rgb = match img.as_rgb8() {
        Some(existing) => existing,
        None => {
            owned = img.to_rgb8();
            &owned
        }
    };
    JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
        .encode(rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|error| EncodeFailed {
            format: "JPEG",
            error,
        })?;
    Ok(Encoded {
        mime: "image/jpeg",
        width,
        height,
        bytes,
    })
}
