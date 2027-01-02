//! How the files that decide about trust are read, locked and written: `state/mesh/*`, and
//! `mesh.toml`, `reach.toml` and `guests.toml` in the configuration.
//!
//! Every change of one takes the lock of that file, reads the file again inside it and writes it
//! whole, since the node and other programs change them side by side. Nobody starts from a copy in
//! memory.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use legion_os::OsError;
use legion_os::atomic::WriteOptions;
use legion_os::lock::{FileLock, LockMode};
use legion_os::open_regular::{OpenRegularError, open_regular_read};
use legion_os::private::write_private;
use legion_proto::{ErrorBody, ErrorCode};

use crate::audit::create_private_dir_all;
use crate::config::{Document, must_reach_disk, parse};

/// How long a change waits for another one of the same file. Each takes milliseconds.
const PATIENCE: Duration = Duration::from_secs(5);

/// The pauses before a file that cannot be read for a moment is tried again: this process may have
/// too many files open, and on Windows somebody may be replacing it.
const AGAIN: [u64; 4] = [5, 20, 80, 200];

/// The lock of a file in the configuration folder.
pub(crate) fn lock_beside(file: &Path) -> PathBuf {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    file.with_file_name(format!(".{name}.lock"))
}

/// Does `change` while it holds `lock`, which no other program has then.
pub(crate) fn locked<T>(
    lock: &Path,
    change: impl FnOnce() -> Result<T, ErrorBody>,
) -> Result<T, ErrorBody> {
    let held = hold(lock)?;
    let result = change();
    drop(held);
    result
}

/// Takes `lock`, and makes its folder if it has to.
pub(crate) fn hold(lock: &Path) -> Result<FileLock, ErrorBody> {
    if let Some(folder) = lock.parent() {
        private_folder(folder)?;
    }
    FileLock::acquire_private_timeout(lock, LockMode::Exclusive, PATIENCE).map_err(|error| {
        match error {
            OsError::TimedOut { .. } | OsError::WouldBlock { .. } => ErrorBody::new(
                ErrorCode::Busy,
                format!("Another program holds {} and does not end.", lock.display()),
            )
            .with_hint("Try again. If it stays like this, look for a legion that hangs."),
            error => cannot_write(lock, &error),
        }
    })
}

/// Makes a folder that only this account can look into. One that is there is left as it is.
pub(crate) fn private_folder(folder: &Path) -> Result<(), ErrorBody> {
    if folder.is_dir() {
        return Ok(());
    }
    create_private_dir_all(folder).map_err(|error| cannot_write(folder, &error))
}

/// Writes a file whole or not at all, for this account only.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let options = WriteOptions::default().no_sync(!must_reach_disk());
    write_private(path, bytes, options).map_err(|error| cannot_write(path, &error))
}

fn cannot_write(path: &Path, error: &dyn std::fmt::Display) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!("{} cannot be written: {error}.", path.display()),
    )
    .with_hint("Make its folder writable by the account legion runs as, and see that the disk is not full.")
}

/// The bytes of a file, `None` if there is none, and an error if it has more than `most`.
pub(crate) fn read(path: &Path, most: u64) -> Result<Option<Vec<u8>>, String> {
    let mut pauses = AGAIN.into_iter();
    loop {
        let error = match read_once(path, most) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(Unread::Missing) => return Ok(None),
            Err(Unread::Never(why)) => return Err(why),
            Err(Unread::Now(error)) => error,
        };
        match pauses.next() {
            Some(pause) => std::thread::sleep(Duration::from_millis(pause)),
            None => return Err(format!("it cannot be read: {error}")),
        }
    }
}

enum Unread {
    Missing,
    Never(String),
    Now(io::Error),
}

fn read_once(path: &Path, most: u64) -> Result<Vec<u8>, Unread> {
    let (file, _) = open_regular_read(path).map_err(|error| match error {
        OpenRegularError::Io(error) if error.kind() == io::ErrorKind::NotFound => Unread::Missing,
        OpenRegularError::Io(error) => Unread::Now(error),
        OpenRegularError::IsDirectory => Unread::Never("it is a folder".to_owned()),
        OpenRegularError::NotRegularFile => Unread::Never("it is no regular file".to_owned()),
    })?;
    let mut bytes = Vec::new();
    file.take(most + 1)
        .read_to_end(&mut bytes)
        .map_err(Unread::Now)?;
    if bytes.len() as u64 > most {
        return Err(Unread::Never(format!(
            "it is larger than {} KiB",
            most / 1024
        )));
    }
    Ok(bytes)
}

/// An error if a file has more than `most` bytes, before it is read by somebody who has no limit.
pub(crate) fn small_enough(path: &Path, most: u64) -> Result<(), ErrorBody> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > most => Err(unusable(
            path,
            &format!("it is larger than {} KiB", most / 1024),
        )),
        _ => Ok(()),
    }
}

/// The text of a file that a person writes, and what it says. Without one, `new` is its text.
pub(crate) fn read_text<D: Document>(
    path: &Path,
    most: u64,
    new: &str,
) -> Result<(String, D), ErrorBody> {
    let bytes = read(path, most).map_err(|why| unusable(path, &why))?;
    match bytes {
        Some(bytes) => {
            let file = parse::<D>(path, &bytes)?;
            Ok((String::from_utf8_lossy(&bytes).into_owned(), file))
        }
        None => Ok((new.to_owned(), D::default())),
    }
}

pub(crate) fn unusable(path: &Path, why: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!("{} cannot be used: {why}.", path.display()),
    )
    .with_hint("Repair the file. Until then it gives nobody a right.")
}

/// Why a change was not written: the file would not have said what was asked for. `bad` is what is
/// wrong then, and `before` what was wrong already.
pub(crate) fn not_sayable<'a>(
    path: &Path,
    bad: impl Iterator<Item = &'a String>,
    before: impl Iterator<Item = &'a String>,
) -> ErrorBody {
    let before: Vec<&String> = before.collect();
    let why: Vec<&str> = bad
        .filter(|problem| !before.contains(problem))
        .map(String::as_str)
        .collect();
    ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!(
            "{} cannot say this, and is as it was. {}",
            path.display(),
            why.join(" ")
        ),
    )
}
