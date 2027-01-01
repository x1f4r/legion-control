//! Platform-specific filesystem hooks isolated behind uniform signatures.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use legion_os::atomic::{
    FileClaimIdentity, FileIdentity, RenameNoReplaceError, claim_identity_from_file,
    file_identity_from_file, rename_no_replace as os_rename_no_replace,
    replace_file as os_replace_file, symlink_claim_identity as os_symlink_claim_identity,
    symlink_file_identity as os_symlink_file_identity,
};

use crate::error::{Result, classify_io};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static DIR_SYNC_CALLS: AtomicU64 = AtomicU64::new(0);

/// Returns the number of [`sync_dir`] calls made in this test process.
#[cfg(test)]
pub(crate) fn dir_sync_calls() -> u64 {
    DIR_SYNC_CALLS.load(Ordering::Relaxed)
}

/// Returns a crate-unique monotonic counter value for temporary sibling filenames.
pub(crate) fn next_temp_id() -> u64 {
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Single authoritative predicate for names Legion itself creates in user folders.
///
/// Used by manifests, transfers, deletion, sweeps, and sync so internal temporaries and partials
/// are never mistaken for user files. Visible recovery intermediates for two-step case renames
/// (`legion-renaming-*`) are intentionally excluded so an interrupted rename stays visible and
/// recoverable rather than disappearing from listings.
pub fn is_legion_internal_name(name: &str) -> bool {
    name.ends_with(".legion-part")
        || ((name.starts_with(".legion-unpack-")
            || name.starts_with(".legion-link-")
            || name.starts_with(".legion-CaseProbe-")
            || name.starts_with(".legion-NormProbe-")
            || name.starts_with(".legion-move-probe-"))
            && name.ends_with(".tmp"))
        || (name.starts_with('.') && name.contains(".legion-tmp-"))
}

/// Returns `true` when `name` is an ephemeral Legion temporary in a user folder that is safe to
/// remove opportunistically once older than `STALE_TEMP_AGE` and unlocked.
pub fn is_sweepable_temp_name(name: &str) -> bool {
    (name.starts_with(".legion-put-") && name.ends_with(".legion-part"))
        || ((name.starts_with(".legion-unpack-")
            || name.starts_with(".legion-link-")
            || name.starts_with(".legion-CaseProbe-")
            || name.starts_with(".legion-NormProbe-")
            || name.starts_with(".legion-move-probe-"))
            && name.ends_with(".tmp"))
}

/// Returns `true` when `name` matches one of this crate's own temporary file patterns.
pub(crate) fn is_internal_temp_name(name: &str) -> bool {
    is_legion_internal_name(name)
}

/// Replaces `to` with `from` using the shared platform-aware atomic rename (including Windows
/// sharing-violation retries).
pub(crate) fn replace_file(from: &Path, to: &Path) -> Result<()> {
    os_replace_file(from, to).map_err(|e| match e {
        legion_os::OsError::Io { source, .. } => classify_io(to, source),
        other => classify_io(to, io::Error::other(other.to_string())),
    })
}

/// Atomically renames `from` to `to` only when `to` does not exist.
pub(crate) fn rename_no_replace(
    from: &Path,
    to: &Path,
) -> std::result::Result<(), RenameNoReplaceError> {
    os_rename_no_replace(from, to)
}

/// Returns the filesystem identity `(dev, ino, nlink)` of `path` without following symlinks.
pub(crate) fn symlink_file_identity(path: &Path) -> io::Result<FileIdentity> {
    os_symlink_file_identity(path)
}

/// Returns the filesystem identity `(dev, ino, nlink)` of an open [`File`].
pub(crate) fn open_file_identity(file: &File) -> io::Result<FileIdentity> {
    file_identity_from_file(file)
}

/// Returns the strong claim/temp identity `(dev, ino, nlink, ctime, btime)` of `path` without
/// following symlinks.
pub(crate) fn symlink_claim_identity(path: &Path) -> io::Result<FileClaimIdentity> {
    os_symlink_claim_identity(path)
}

/// Returns the strong claim/temp identity `(dev, ino, nlink, ctime, btime)` of an open [`File`].
pub(crate) fn open_claim_identity(file: &File) -> io::Result<FileClaimIdentity> {
    claim_identity_from_file(file)
}

/// Tells a file apart from any other, and from itself once it was written to: what it is, how long,
/// and when it last changed. Windows only says when it was last written to, which can be set back.
pub(crate) type FileState = (FileClaimIdentity, u64, Option<SystemTime>);

/// The [`FileState`] of an open [`File`].
pub(crate) fn open_file_state(file: &File) -> io::Result<FileState> {
    let meta = file.metadata()?;
    Ok((open_claim_identity(file)?, meta.len(), meta.modified().ok()))
}

/// The [`FileState`] of what `path` names, without following symlinks.
pub(crate) fn symlink_file_state(path: &Path) -> io::Result<FileState> {
    let meta = fs::symlink_metadata(path)?;
    Ok((
        symlink_claim_identity(path)?,
        meta.len(),
        meta.modified().ok(),
    ))
}

/// Opens a file to read it while nobody can write to it, which others can still rename or delete.
/// `None` where somebody has it open for writing, and on systems that have no such thing.
#[cfg(windows)]
pub(crate) fn open_unwritable(path: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
        .ok()
}

/// Nothing keeps others from writing to a file here.
#[cfg(not(windows))]
pub(crate) fn open_unwritable(_path: &Path) -> Option<File> {
    None
}

/// Flushes directory metadata to durable storage on Unix after a rename or entry creation.
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(test)]
    DIR_SYNC_CALLS.fetch_add(1, Ordering::Relaxed);
    let handle = fs::File::open(dir).map_err(|e| classify_io(dir, e))?;
    handle.sync_all().map_err(|e| classify_io(dir, e))
}

/// No-op on non-Unix platforms where directories cannot be synced via `File::open`.
#[cfg(not(unix))]
pub(crate) fn sync_dir(_dir: &Path) -> Result<()> {
    #[cfg(test)]
    DIR_SYNC_CALLS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Returns Unix permission bits (`0o7777` mask) on Unix and `None` on non-Unix platforms.
#[cfg(unix)]
pub(crate) fn entry_mode(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o7777)
}

/// Returns `None` on non-Unix platforms where POSIX mode bits do not exist.
#[cfg(not(unix))]
pub(crate) fn entry_mode(_meta: &fs::Metadata) -> Option<u32> {
    None
}

/// Returns a stable 64-bit file identity derived from `(dev, ino)` on Unix so coarse-timestamp
/// filesystems can still distinguish atomically replaced files of equal size and mtime.
#[cfg(unix)]
pub(crate) fn file_id(meta: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&meta.dev().to_le_bytes());
    input[8..].copy_from_slice(&meta.ino().to_le_bytes());
    let digest = blake3::hash(&input);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest.as_bytes()[..8]);
    Some(u64::from_le_bytes(out))
}

/// Returns `None` on non-Unix platforms without raw OS file handles.
#[cfg(not(unix))]
pub(crate) fn file_id(_meta: &fs::Metadata) -> Option<u64> {
    None
}

/// Creates a brand-new file with mode `0o600` on Unix so in-flight partial data is private.
#[cfg(unix)]
pub(crate) fn create_new_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Creates a brand-new file on non-Unix platforms.
#[cfg(not(unix))]
pub(crate) fn create_new_private(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Applies POSIX permission bits on Unix; no-op on non-Unix platforms.
#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| classify_io(path, e))
}

/// No-op on platforms without POSIX permission bits.
#[cfg(not(unix))]
pub(crate) fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// [`set_mode`] of an open file, whatever its name means by now.
#[cfg(unix)]
pub(crate) fn set_open_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

/// No-op on platforms without POSIX permission bits.
#[cfg(not(unix))]
pub(crate) fn set_open_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Creates or atomically replaces a symbolic link on Unix, returning `Ok(true)`.
///
/// Creating the symlink at a sibling temporary name and renaming prevents following an existing
/// symlink at `dest` and never leaves a window where `dest` is missing.
#[cfg(unix)]
pub(crate) fn create_symlink_atomic(target: &Path, dest: &Path) -> Result<bool> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    loop {
        let seq = next_temp_id();
        let tmp = parent.join(format!(".legion-link-{pid}-{seq}.tmp"));
        match std::os::unix::fs::symlink(target, &tmp) {
            Ok(()) => {
                if let Err(err) = replace_file(&tmp, dest) {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                return Ok(true);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(classify_io(&tmp, err)),
        }
    }
}

/// Creates a symbolic link on Unix without replacing an existing entry, returning `Ok(true)`.
///
/// Fails with [`io::ErrorKind::AlreadyExists`] atomically if `dest` already exists.
#[cfg(unix)]
pub(crate) fn create_symlink_no_replace(target: &Path, dest: &Path) -> io::Result<bool> {
    std::os::unix::fs::symlink(target, dest).map(|()| true)
}

/// Skips symlink creation on Windows, where creating symlinks normally requires elevation.
#[cfg(not(unix))]
pub(crate) fn create_symlink_no_replace(_target: &Path, _dest: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Skips symlink creation on Windows, where creating symlinks normally requires elevation.
#[cfg(not(unix))]
pub(crate) fn create_symlink_atomic(_target: &Path, _dest: &Path) -> Result<bool> {
    Ok(false)
}

/// Reads from `file` at `offset` without moving a cursor another thread relies on.
#[cfg(unix)]
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

/// Reads from `file` at `offset`; Windows moves the file pointer, which no caller relies on.
#[cfg(windows)]
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

/// Positioned reads are unavailable here, so callers read the file in one pass instead.
#[cfg(not(any(unix, windows)))]
pub(crate) fn read_at(_file: &File, _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}
