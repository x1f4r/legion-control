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
