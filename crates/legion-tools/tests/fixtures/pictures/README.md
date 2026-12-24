# Picture fixtures

Small pictures for the `fs.thumb` tests, all made for this repository and covered by its
license. Except for the lossy WebP files, each is a 128x96 (or 256x192) "quadrant" picture: red top-left, green top-right, blue
bottom-left, white bottom-right, so a test can tell whether orientation was applied.

| File | What it exercises |
| --- | --- |
| `quadrants.jpg` | The source picture; also the preview the UI tests wrap in raw containers. |
| `quadrants-rotate90.heic` | `irot` 270° counter-clockwise (displays 96x128), plus an EXIF block that still says orientation 6, which must be ignored. |
| `quadrants-mirror.heic` | `imir` left-right mirror. |
| `quadrants-grid-thumb.heic` | 256x192 primary picture as a 2x2 grid of 128x128 tiles, with a 128x96 thumbnail item. |
| `quadrants-10bit-444.heic` | 10-bit 4:4:4 coding. |
| `alpha.heic` | Alpha plane (red and translucent blue on transparent). |
| `alpha-thumb.heic` | The same picture with a 64x48 thumbnail item, which must not replace the transparent picture. |
| `lossy-1920x1080.webp`, `lossy-alpha-1920x1080.webp`, `lossy-animated-1280x720.webp` | Lossy WebP, which nothing in the tests can write. |

How they were made (ImageMagick 7, libheif 1.23.6 `heif-enc` with its x265 encoder):

```sh
magick -size 128x96 xc:white \
  \( -size 64x48 xc:'#e01010' \) -geometry +0+0 -composite \
  \( -size 64x48 xc:'#10c010' \) -geometry +64+0 -composite \
  \( -size 64x48 xc:'#1010e0' \) -geometry +0+48 -composite quad.png
magick quad.png -quality 90 quadrants.jpg
# quadrants-o6.jpg / quadrants-o2.jpg: quadrants.jpg with an EXIF APP1 segment holding only
# orientation 6 / 2, inserted after SOI. heif-enc turns EXIF orientation into irot/imir.
heif-enc -q 60 quadrants-o6.jpg -o quadrants-rotate90.heic
heif-enc -q 60 quadrants-o2.jpg -o quadrants-mirror.heic
# The 256x192 grid source is the same layout at twice the size.
heif-enc -q 60 --cut-tiles 128 -t 128 quad256.jpg -o quadrants-grid-thumb.heic
magick quad.png -depth 16 PNG48:quad16.png
heif-enc -q 70 -b 10 -p chroma=444 quad16.png -o quadrants-10bit-444.heic
magick -size 128x96 xc:none -fill '#e01010' -draw "rectangle 0,0 63,47" \
  -fill '#1010e0cc' -draw "rectangle 64,48 127,95" alpha.png
heif-enc -q 70 alpha.png -o alpha.heic
heif-enc -q 70 -t 64 alpha.png -o alpha-thumb.heic
```

The three `lossy-*.webp` are waves of colour in the size their names give, smooth so that they stay
small: plain, with an alpha plane, and with two frames. Pillow wrote them with libwebp 1.6.0, at
quality 80 and the animation at 75. What decoding them takes depends on their size and kind, which
is what `fs.thumb` has to foresee.

The encoders' licenses do not extend to their output. TIFF and camera raw fixtures are built in
test code instead (`crates/legion-testkit/src/pictures.rs`).

## Hostile files

`hostile/` holds small synthetic files from a hostile-input review of the picture decoders. Each
one made a decoder panic, allocate far more than its size, or spend seconds on almost nothing;
the tests check that each now ends in a clean error. They were written byte by byte or found by
mutating the fixtures above, and contain no picture content of their own.

| File | What it exercises |
| --- | --- |
| `planar-tiled-rgb8.tif` | A spec-valid planar (PlanarConfiguration 2) tiled RGB TIFF that trips an assertion in `tiff` 0.11.3. |
| `tiff-fuzz-panic-1.tif`, `tiff-fuzz-worker-crash-1.tif`, `tiff-fuzz-worker-crash-2.tif`, `tiff-fuzz-mem-1.tif` to `tiff-fuzz-mem-4.tif` | Mutated planar tiled TIFFs that tripped the same assertion or asked `tiff` for 256 MiB. |
| `heic-sps-bit-depth-overflow.heic`, `heic-fuzz-panic-1.heic`, `heic-fuzz-panic-2.heic` | HEVC parameter sets whose bit depth fields overflow inside `heic-rs` 0.1.5 (a panic in debug builds only). |
| `tiff-float-predictor-wide-tile.tif` | A 1x1 floating-point picture in tiles 20,000,000 pixels wide, for which `tiff` allocated a 320 MiB row. |
| `tiff-strip-offsets-prealloc.tif` | A 16x16 picture that lists 8,000,000 strips, which `tiff` reserved memory for before reading any. |
| `tiff-fuzz-mem-5.tif` | A Photometric field with 1,441,793 values, which `tiff` read in full. |
| `tiff-jpeg-compression.tif` | JPEG-in-TIFF whose one strip is a 16384x16384 JPEG; `tiff` decodes it with no size limit. |
| `heic-iloc-zero-width.heic` | Item locations whose extents take no bytes, 65535 per item, for which `heic-rs` reserved 120 MiB. |
| `heic-ispe-sps-mismatch.heic` | A 16x16 `ispe` over HEVC parameter sets that code a 16384x16384 frame. |
