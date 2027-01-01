//! Desktop pairing from a screenshot selected in the native file chooser, or from the pictures of a
//! camera that the page shows. The webview never supplies a file path. Only a parsed invite leaves
//! this module.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::Serialize;

use crate::backend::{AppError, ErrorCode};
use crate::commands::ScanInviteResult;
use crate::updater::SharedUpdater;

const MAX_BYTES: u64 = 12 * 1024 * 1024;
/// Longest side of a camera picture. The page sends them smaller.
const MAX_FRAME_SIDE: u32 = 2048;

/// What one camera picture shows.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct FrameResult {
    /// The one Legion invite in sight.
    invite: Option<String>,
    /// True when there is a readable code, but not one from Legion.
    other: bool,
}

/// Looks for an invite in one camera picture: `luma` is a brightness byte for each pixel, row by
/// row, in base64.
#[tauri::command]
pub(crate) async fn scan_invite_frame(
    width: u32,
    height: u32,
    luma: String,
) -> Result<FrameResult, AppError> {
    let bad = || AppError::new(ErrorCode::InvalidArgs, "The camera picture is damaged.");
    if !(21..=MAX_FRAME_SIDE).contains(&width) || !(21..=MAX_FRAME_SIDE).contains(&height) {
        return Err(bad());
    }
    let luma = base64::engine::general_purpose::STANDARD
        .decode(luma)
        .map_err(|_| bad())?;
    let (w, h) = (width as usize, height as usize);
    if luma.len() != w * h {
        return Err(bad());
    }
    tokio::task::spawn_blocking(move || read_frame(w, h, luma))
        .await
        .map_err(|_| bad())
}

fn read_frame(w: usize, h: usize, mut luma: Vec<u8>) -> FrameResult {
    let mut found = read_codes(w, h, &luma);
    if found.is_empty() {
        // A dim room makes the picture grainy. Softened, a dense code can still be read.
        found = read_codes(w, h, &soften(w, h, &luma));
    }
    if found.is_empty() {
        // A dark terminal may show the code light on dark.
        luma.iter_mut().for_each(|pixel| *pixel = !*pixel);
        found = read_codes(w, h, &luma);
    }
    FrameResult {
        // Two different invites in sight: wait until the person shows one.
        invite: match found.invites.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        },
        other: found.other && found.invites.is_empty(),
    }
}

#[derive(Default)]
struct Codes {
    invites: Vec<String>,
    other: bool,
}

impl Codes {
    fn is_empty(&self) -> bool {
        self.invites.is_empty() && !self.other
    }
}

/// Every pixel becomes the mean of itself and its neighbours; the outermost ones stay.
fn soften(w: usize, h: usize, luma: &[u8]) -> Vec<u8> {
    let mut soft = luma.to_vec();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let sum: u32 = (y - 1..=y + 1)
                .flat_map(|row| &luma[row * w + x - 1..=row * w + x + 1])
                .map(|&pixel| u32::from(pixel))
                .sum();
            soft[y * w + x] = u8::try_from(sum / 9).unwrap_or(u8::MAX);
        }
    }
    soft
}

/// Reads every QR code in a grey picture.
fn read_codes(w: usize, h: usize, luma: &[u8]) -> Codes {
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| luma[y * w + x]);
    let mut codes = Codes::default();
    for grid in prepared.detect_grids() {
        let Ok((_, text)) = grid.decode() else {
            continue;
        };
        if legion_link::Invite::parse(&text).is_ok() {
            codes.invites.push(text.trim().to_owned());
        } else {
            codes.other = true;
        }
    }
    codes
}

#[tauri::command]
pub(crate) async fn scan_invite(
    updater: tauri::State<'_, SharedUpdater>,
) -> Result<ScanInviteResult, AppError> {
    let _guard = updater.0.track_external_operation();
    let file = choose_image()
        .await
        .ok_or_else(|| AppError::new(ErrorCode::Cancelled, "No image selected."))?;
    let content = tokio::task::spawn_blocking(move || read_invite(&file))
        .await
        .map_err(|_| invalid_image())??;
    Ok(ScanInviteResult::Scanned { content })
}

async fn choose_image() -> Option<PathBuf> {
    const TITLE: &str = "Open a Legion invite";
    const NAME: &str = "QR image";
    #[cfg(target_os = "linux")]
    if let Some(paths) = crate::linux_desktop::choose_files(crate::linux_desktop::FileQuestion {
        title: TITLE,
        multiple: false,
        only: Some((NAME, &["image/png", "image/jpeg"])),
    })
    .await
    {
        return paths.into_iter().next();
    }
    let file = rfd::AsyncFileDialog::new()
        .set_title(TITLE)
        .add_filter(NAME, &["png", "jpg", "jpeg"])
        .pick_file()
        .await?;
    Some(file.path().to_path_buf())
}

fn invalid_image() -> AppError {
    AppError::new(ErrorCode::InvalidArgs, "Could not read the invite image.")
        .with_hint("Choose a PNG or JPEG under 12 MiB cropped to the QR code, or paste the invite.")
}

fn read_invite(path: &Path) -> Result<String, AppError> {
    if !path.is_file() {
        return Err(invalid_image());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| invalid_image())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid_image());
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| invalid_image())?;
    if !matches!(
        reader.format(),
        Some(image::ImageFormat::Png | image::ImageFormat::Jpeg)
    ) {
        return Err(invalid_image());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let gray = reader.decode().map_err(|_| invalid_image())?.into_luma8();
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    if w < 21 || h < 21 {
        return Err(invalid_image());
    }
    let mut invites = read_codes(w, h, gray.as_raw()).invites;
    if invites.len() > 1 {
        return Err(AppError::new(
            ErrorCode::InvalidArgs,
            "Crop the image to a single Legion invite.",
        ));
    }
    invites.pop().ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidArgs,
            "No Legion invite found in this image.",
        )
        .with_hint("Include the entire QR code and its border, or paste the invite.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use qrcode::{Color, QrCode};

    #[test]
    fn reads_only_one_legion_invite() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invite.png");
        std::fs::write(&path, "invalid")?;
        assert!(read_invite(&path).is_err());
        let invite = legion_link::Invite {
            v: legion_link::INVITE_VERSION,
            id: "inv-test-1".into(),
            node: "tower".into(),
            hosts: vec!["tower.example.net".into()],
            port: 22,
            user: "me".into(),
            host_keys: vec![legion_link::DeviceKey::generate()?.public_key_line("host")?],
            key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            principal: "phone".into(),
            expires: "2099-01-01T00:00:00Z".into(),
        }
        .encode()?;
        for (text, copies) in [("unrelated", 1), (&invite[..], 1), (&invite[..], 2)] {
            let code = QrCode::new(text).map_err(|_| "test invite too large")?;
            let side = (code.width() as u32 + 8) * 5;
            let image = image::GrayImage::from_fn(side * copies, side, |x, y| {
                let x = (x % side / 5) as usize;
                let y = (y / 5) as usize;
                let inner = 4..code.width() + 4;
                let dark =
                    inner.contains(&x) && inner.contains(&y) && code[(x - 4, y - 4)] == Color::Dark;
                image::Luma([if dark { 0 } else { 255 }])
            });
            image.save(&path)?;
            let (w, h) = (image.width() as usize, image.height() as usize);
            let seen = read_frame(w, h, image.as_raw().clone());
            let inverted = image.as_raw().iter().map(|pixel| !pixel).collect();
            assert_eq!(read_frame(w, h, inverted).invite, seen.invite);
            assert_eq!(seen.other, text == "unrelated");
            assert_eq!(
                seen.invite.as_deref(),
                (copies == 1 && text == invite).then_some(&invite[..])
            );
            if copies == 1 && text == invite {
                assert_eq!(read_invite(&path).map_err(|e| e.message)?, invite);
            } else {
                assert!(read_invite(&path).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn softening_takes_out_single_grains() {
        let mut grainy = vec![90_u8; 25];
        grainy[12] = 180;
        let soft = soften(5, 5, &grainy);
        assert_eq!(soft[12], 100);
        assert_eq!(soft[0], 90);
    }

    #[tokio::test]
    async fn refuses_a_camera_picture_that_is_not_what_it_says() {
        for (w, h, luma) in [
            (64, 64, "AAAA"),
            (1, 1, "AA=="),
            (64, 64, "?"),
            (9999, 21, ""),
        ] {
            assert!(scan_invite_frame(w, h, luma.to_owned()).await.is_err());
        }
        let blank = base64::engine::general_purpose::STANDARD.encode([200_u8; 64 * 64]);
        let seen = scan_invite_frame(64, 64, blank).await;
        assert_eq!(seen.ok(), Some(FrameResult::default()));
    }
}
