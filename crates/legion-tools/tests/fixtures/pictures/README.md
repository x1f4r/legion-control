# Picture fixtures

Small pictures for the `fs.thumb` tests, all made for this repository and covered by its
license. Each is a 128x96 (or 256x192) "quadrant" picture: red top-left, green top-right, blue
bottom-left, white bottom-right, so a test can tell whether orientation was applied.

| File | What it exercises |
| --- | --- |
| `quadrants.jpg` | The source picture; also the preview the UI tests wrap in raw containers. |
| `quadrants-rotate90.heic` | `irot` 270° counter-clockwise (displays 96x128), plus an EXIF block that still says orientation 6, which must be ignored. |
| `quadrants-mirror.heic` | `imir` left-right mirror. |
| `quadrants-grid-thumb.heic` | 256x192 primary picture as a 2x2 grid of 128x128 tiles, with a 128x96 thumbnail item. |
| `quadrants-10bit-444.heic` | 10-bit 4:4:4 coding. |
| `alpha.heic` | Alpha plane (red and translucent blue on transparent). |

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
```

The encoders' licenses do not extend to their output. TIFF and camera raw fixtures are built in
test code instead (`tests/support/picture_fixtures.rs`).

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
