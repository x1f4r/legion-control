//! Finding and clearing the files an iOS app keeps for its transfers.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Where the file recorded as `stored` is now. iOS gives the app another folder with every
/// update, so a path saved before one is looked up again in the same one of `dirs`.
pub fn current_path(stored: &str, dirs: &[&Path]) -> PathBuf {
    let stored = Path::new(stored);
    if dirs.iter().any(|dir| stored.starts_with(dir)) {
        return stored.to_owned();
    }
    let parts: Vec<_> = stored.components().collect();
    for dir in dirs {
        // The last two folders tell `dirs` apart and are the same in every container.
        let mut tail: Vec<_> = dir.components().rev().take(2).collect();
        tail.reverse();
        if let Some(at) = parts.windows(tail.len()).position(|part| part == tail) {
            let rest = &parts[at + tail.len()..];
            if rest.iter().all(|part| matches!(part, Component::Normal(_))) {
                return dir.join(rest.iter().collect::<PathBuf>());
            }
        }
    }
    stored.to_owned()
}

/// The one file in `dir`.
pub fn first_file(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.is_file())
}

/// Removes everything in `dir` whose name is not in `keep`.
pub fn sweep(dir: &Path, keep: &HashSet<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !keep.contains(entry.file_name().to_string_lossy().as_ref()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_path_from_before_an_update_is_found_in_the_new_container() {
        let downloads = Path::new("/c/NEW/Documents/Downloads");
        let picked = Path::new("/c/NEW/Library/Application Support/app/transfers/picked");
        let dirs = [downloads, picked];
        let at = |stored: &str| current_path(stored, &dirs);

        assert_eq!(
            at("/c/OLD/Documents/Downloads/notes.txt"),
            downloads.join("notes.txt")
        );
        assert_eq!(
            at("/c/OLD/Library/Application Support/app/transfers/picked/A1/b.mov"),
            picked.join("A1/b.mov")
        );
        // Already right, also when its own name repeats the folders'.
        let current = "/c/NEW/Documents/Downloads/Documents/Downloads/x";
        assert_eq!(at(current), Path::new(current));
        // Nothing of ours, or a way out of the folder, stays what it was.
        for other in ["/etc/hosts", "/c/OLD/Documents/Downloads/../../secret"] {
            assert_eq!(at(other), Path::new(other));
        }
    }

    #[test]
    fn sweep_keeps_what_an_upload_still_needs() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["needed", "left"] {
            fs::create_dir(dir.path().join(name)).unwrap();
            fs::write(dir.path().join(name).join("photo.heic"), name).unwrap();
        }
        sweep(dir.path(), &HashSet::from(["needed".to_owned()]));
        let kept = first_file(&dir.path().join("needed")).unwrap();
        assert_eq!(fs::read_to_string(kept).unwrap(), "needed");
        assert!(!dir.path().join("left").exists());
        assert!(first_file(dir.path()).is_none(), "a folder is no file");
        sweep(&dir.path().join("missing"), &HashSet::new());
    }
}
