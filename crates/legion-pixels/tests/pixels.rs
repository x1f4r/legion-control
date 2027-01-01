//! What the resized and encoded pictures look like. Outside the library, or Cargo would optimise all
//! of it a second time for them.

#![allow(clippy::unwrap_used)]

use image::DynamicImage;
use legion_pixels::{Fit, encode, resize};

#[test]
fn fast_box_downscale_matches_contain_and_cover_dimensions_and_colors() {
    // 800x600 RGB8 with distinct colored quadrants: red TL, green TR, blue BL, white BR.
    let mut rgb = image::RgbImage::new(800, 600);
    for (x, y, px) in rgb.enumerate_pixels_mut() {
        *px = match (x < 400, y < 300) {
            (true, true) => image::Rgb([240, 20, 20]),
            (false, true) => image::Rgb([20, 220, 40]),
            (true, false) => image::Rgb([30, 50, 230]),
            (false, false) => image::Rgb([230, 230, 230]),
        };
    }
    let dyn_rgb = DynamicImage::ImageRgb8(rgb);

    let contain = resize(&dyn_rgb, 200, Fit::Contain);
    assert_eq!((contain.width(), contain.height()), (200, 150));
    let c_rgb = contain.to_rgb8();
    assert_eq!(c_rgb.get_pixel(20, 20).0, [240, 20, 20]);
    assert_eq!(c_rgb.get_pixel(180, 20).0, [20, 220, 40]);
    assert_eq!(c_rgb.get_pixel(20, 130).0, [30, 50, 230]);
    assert_eq!(c_rgb.get_pixel(180, 130).0, [230, 230, 230]);

    let cover = resize(&dyn_rgb, 150, Fit::Cover);
    assert_eq!((cover.width(), cover.height()), (150, 150));
    let v_rgb = cover.to_rgb8();
    assert_eq!(v_rgb.get_pixel(20, 20).0, [240, 20, 20]);
    assert_eq!(v_rgb.get_pixel(130, 130).0, [230, 230, 230]);

    // RGBA8 transparency preservation
    let rgba = image::RgbaImage::from_pixel(400, 400, image::Rgba([10, 200, 100, 128]));
    let out_rgba = resize(&DynamicImage::ImageRgba8(rgba), 100, Fit::Contain);
    assert_eq!((out_rgba.width(), out_rgba.height()), (100, 100));
    assert_eq!(out_rgba.to_rgba8().get_pixel(50, 50).0, [10, 200, 100, 128]);

    // Luma8
    let gray = image::GrayImage::from_pixel(600, 300, image::Luma([177]));
    let out_gray = resize(&DynamicImage::ImageLuma8(gray), 150, Fit::Contain);
    assert_eq!((out_gray.width(), out_gray.height()), (150, 75));
    assert_eq!(out_gray.to_luma8().get_pixel(10, 10).0, [177]);
}

#[test]
fn transparency_decides_the_format() {
    let picture = |alpha| {
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            96,
            64,
            image::Rgba([9, 99, 200, alpha]),
        ))
    };
    let opaque = encode(&picture(255)).unwrap();
    assert_eq!(
        (opaque.mime, opaque.width, opaque.height),
        ("image/jpeg", 96, 64)
    );
    let clear = encode(&picture(254)).unwrap();
    assert_eq!(clear.mime, "image/png");
    let back = image::load_from_memory(&clear.bytes).unwrap().to_rgba8();
    assert_eq!(back.get_pixel(50, 30).0, [9, 99, 200, 254]);
}
