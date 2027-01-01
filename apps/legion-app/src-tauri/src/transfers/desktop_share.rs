//! Files handed to the desktop app from outside: dropped on its window or its icon, or given by a
//! file manager's "Open with". They take the same way as a share on a phone: the share screen asks
//! where to, and the upload queue sends them.
//!
//! The page only ever learns names and sizes. The paths stay here, and in a file beside the queue so
//! that an unfinished send goes on after a restart.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::share::{MAX_SHARE_ITEMS, NativeShare, NativeShareItem, SHARE_SOURCE_GONE, ShareKind};
use super::{mime_for_file_name, upload_file_name};
use crate::backend::{AppError, ErrorCode};

const FILENAME: &str = "shares.json";
/// Finished shares are dropped without word, so the oldest make room. One still needed stays.
const MAX_HELD: usize = 20;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Held {
    next: u64,
    /// Paths by share number, in item order.
    shares: BTreeMap<u64, Vec<PathBuf>>,
}

/// Files waiting to be sent or being sent.
pub struct DesktopShares {
    file: PathBuf,
    held: Mutex<Held>,
    waiting: Mutex<Option<NativeShare>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn share_id(number: u64) -> String {
    format!("desk-{number}")
}

fn number(share_id: &str) -> Option<u64> {
    share_id.strip_prefix("desk-")?.parse().ok()
}

impl DesktopShares {
    /// Reads what an earlier run still held.
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("transfers").join(FILENAME);
        let held = std::fs::read(&file)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        Self {
            file,
            held: Mutex::new(held),
            waiting: Mutex::new(None),
        }
    }

    fn save(&self, held: &Held) {
        let Ok(raw) = serde_json::to_vec(held) else {
            return;
        };
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let part = self.file.with_extension("json.part");
        if std::fs::write(&part, raw).is_ok() {
            let _ = std::fs::rename(&part, &self.file);
        }
    }

    /// Takes `paths` as the share to show next. Folders and what cannot be read are counted, not
    /// sent. False when there is nothing at all. The shares `in_use` are kept, however many.
    pub fn offer(&self, paths: &[PathBuf], in_use: &HashSet<String>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let mut kept = Vec::new();
        let mut items = Vec::new();
        let mut skipped: u32 = 0;
        let mut folders: u32 = 0;
        for path in paths {
            let meta = std::fs::metadata(path).ok();
            if meta.as_ref().is_some_and(|meta| meta.is_dir()) {
                folders = folders.saturating_add(1);
                continue;
            }
            let meta = meta.filter(|meta| meta.is_file());
            let (Some(meta), Ok(path)) = (meta, std::path::absolute(path)) else {
                skipped = skipped.saturating_add(1);
                continue;
            };
            if kept.len() == MAX_SHARE_ITEMS {
                break;
            }
            let name = path
                .file_name()
                .map(|name| upload_file_name(&name.to_string_lossy()))
                .unwrap_or_default();
            items.push(NativeShareItem {
                n: kept.len() as u32,
                size: Some(meta.len()),
                mime: Some(mime_for_file_name(&name).to_owned()),
                name,
            });
            kept.push(path);
        }
        let truncated = paths.len() - (skipped + folders) as usize > kept.len();

        let mut held = lock(&self.held);
        held.next += 1;
        let id = held.next;
        held.shares.insert(id, kept);
        while held.shares.len() > MAX_HELD {
            let Some(oldest) = held
                .shares
                .keys()
                .copied()
                .find(|old| *old != id && !in_use.contains(&share_id(*old)))
            else {
                break;
            };
            held.shares.remove(&oldest);
        }
        self.save(&held);
        drop(held);
        *lock(&self.waiting) = Some(NativeShare {
            share_id: share_id(id),
            kind: ShareKind::Files,
            skipped,
            folders,
            truncated,
            items,
            ..NativeShare::default()
        });
        true
    }

    /// The share not shown yet, once.
    pub fn take(&self) -> Option<NativeShare> {
        lock(&self.waiting).take()
    }

    /// Where item `n` of a share lies on this computer.
    pub fn path(&self, share_id: &str, n: u32) -> Result<PathBuf, AppError> {
        number(share_id)
            .and_then(|id| lock(&self.held).shares.get(&id)?.get(n as usize).cloned())
            .filter(|path| path.is_file())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::NotFound,
                    "The file is no longer where it was on this computer.",
                )
                .with_details(json!({ "reason": SHARE_SOURCE_GONE }))
            })
    }

    /// Forgets a share.
    pub fn release(&self, share_id: &str) {
        let Some(id) = number(share_id) else { return };
        let mut held = lock(&self.held);
        if held.shares.remove(&id).is_some() {
            self.save(&held);
        }
    }
}

/// The files named on a command line, as a file manager starts an app to open them. Options are not
/// files, and a relative name counts from the folder the command was typed in.
pub(crate) fn files_in_args(args: impl IntoIterator<Item = OsString>, cwd: &Path) -> Vec<PathBuf> {
    args.into_iter()
        .filter(|arg| !arg.is_empty() && !arg.to_string_lossy().starts_with('-'))
        .filter_map(|arg| match arg.to_str() {
            Some(text) if text.starts_with("file:") => {
                tauri::Url::parse(text).ok()?.to_file_path().ok()
            }
            Some(text) if text.contains("://") => None,
            _ => Some(cwd.join(arg)),
        })
        .filter(|path| path.exists())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn dropped_files_are_offered_by_name_and_found_by_number() -> TestResult {
        let dir = tempfile::tempdir()?;
        let photo = dir.path().join("photo.jpg");
        std::fs::write(&photo, b"1234")?;
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder)?;

        let shares = DesktopShares::load(dir.path());
        assert!(!shares.offer(&[], &HashSet::new()));
        assert!(shares.offer(
            &[photo.clone(), folder, dir.path().join("missing")],
            &HashSet::new()
        ));

        let share = shares.take().ok_or("no share waiting")?;
        assert!(shares.take().is_none(), "a share is handed over once");
        assert_eq!((share.skipped, share.folders), (1, 1));
        assert!(!share.truncated);
        let [item] = share.items.as_slice() else {
            return Err("one file expected".into());
        };
        assert_eq!((item.name.as_str(), item.size), ("photo.jpg", Some(4)));
        assert_eq!(shares.path(&share.share_id, 0)?, photo);
        assert!(shares.path(&share.share_id, 1).is_err());
        assert!(shares.path("../etc", 0).is_err());
        Ok(())
    }

    #[test]
    fn an_unfinished_share_outlives_the_app_and_a_released_one_does_not() -> TestResult {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let shares = DesktopShares::load(dir.path());
        shares.offer(std::slice::from_ref(&file), &HashSet::new());
        let id = shares.take().ok_or("no share")?.share_id;

        let again = DesktopShares::load(dir.path());
        assert_eq!(again.path(&id, 0)?, file);
        again.offer(std::slice::from_ref(&file), &HashSet::new());
        assert_ne!(again.take().ok_or("no share")?.share_id, id);

        std::fs::remove_file(&file)?;
        let gone = again.path(&id, 0).err().ok_or("a gone file was found")?;
        assert_eq!(
            gone.details
                .and_then(|d| d["reason"].as_str().map(str::to_owned)),
            Some(SHARE_SOURCE_GONE.to_owned())
        );
        again.release(&id);
        assert!(
            !lock(&DesktopShares::load(dir.path()).held)
                .shares
                .contains_key(&1)
        );
        Ok(())
    }

    #[test]
    fn only_shares_nothing_needs_make_room_for_new_ones() -> TestResult {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let files = std::slice::from_ref(&file);
        let shares = DesktopShares::load(dir.path());
        let paused = HashSet::from([share_id(1)]);
        for _ in 0..=MAX_HELD {
            shares.offer(files, &paused);
        }
        assert_eq!(shares.path(&share_id(1), 0)?, file, "its upload is paused");
        assert!(shares.path(&share_id(2), 0).is_err(), "nothing needs it");
        assert_eq!(lock(&shares.held).shares.len(), MAX_HELD);

        let all: HashSet<_> = (1..100).map(share_id).collect();
        shares.offer(files, &all);
        assert!(shares.path(&share_id(1), 0).is_ok());
        assert!(shares.path(&share_id(3), 0).is_ok());
        Ok(())
    }

    #[test]
    fn only_as_many_files_as_a_share_carries_are_taken() -> TestResult {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let shares = DesktopShares::load(dir.path());
        shares.offer(&vec![file; MAX_SHARE_ITEMS + 1], &HashSet::new());
        let share = shares.take().ok_or("no share")?;
        assert_eq!(share.items.len(), MAX_SHARE_ITEMS);
        assert!(share.truncated);
        Ok(())
    }

    #[test]
    fn files_on_a_command_line_are_told_from_options_and_addresses() -> TestResult {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("with space.txt");
        std::fs::write(&file, b"a")?;
        let url = tauri::Url::from_file_path(&file).map_err(|()| "no url")?;
        let args = [
            "--version",
            "",
            "with space.txt",
            url.as_str(),
            "https://example.com/with",
            "missing.txt",
        ];
        assert_eq!(
            files_in_args(args.map(OsString::from), dir.path()),
            [file.clone(), file]
        );
        Ok(())
    }
}
