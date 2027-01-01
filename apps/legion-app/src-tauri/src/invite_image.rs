//! Desktop pairing from a screenshot selected in the native file chooser.
//! The webview never supplies a file path. Only a parsed invite leaves this module.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use crate::backend::{AppError, ErrorCode};
use crate::commands::ScanInviteResult;
use crate::updater::SharedUpdater;

const MAX_BYTES: u64 = 12 * 1024 * 1024;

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
    let mut prepared =
        rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| gray.as_raw()[y * w + x]);
    let mut invite = None;
    for grid in prepared.detect_grids() {
        if let Ok((_, text)) = grid.decode()
            && legion_link::Invite::parse(&text).is_ok()
        {
            if invite.is_some() {
                return Err(AppError::new(
                    ErrorCode::InvalidArgs,
                    "Crop the image to a single Legion invite.",
                ));
            }
            invite = Some(text.trim().to_owned());
        }
    }
    invite.ok_or_else(|| {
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
            if copies == 1 && text == invite {
                assert_eq!(read_invite(&path).map_err(|e| e.message)?, invite);
            } else {
                assert!(read_invite(&path).is_err());
            }
        }
        Ok(())
    }
}
