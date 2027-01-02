//! Atomic file creation, replacement, and streaming writes.
//!
//! Files are always written to a sibling temporary file in the destination directory, flushed
//! and synced to storage, and then atomically renamed over the target. On Windows, renames
//! over an existing file can transiently fail while search indexers, antivirus scanners, or
//! concurrent readers hold a handle, so [`replace_file`] retries the rename with short backoff
//! rather than ever deleting the destination first.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWriteExt};

use crate::{OsError, Result};

#[cfg(unix)]
#[path = "atomic/unix.rs"]
mod platform;

#[cfg(windows)]
#[path = "atomic/windows.rs"]
mod platform;

/// How long [`replace_file`] keeps retrying transient Windows sharing violations.
#[allow(dead_code)]
pub(crate) const WINDOWS_REPLACE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long [`replace_with_backup`] keeps retrying transient Windows sharing violations before
/// returning the error to the caller for deferral.
#[allow(dead_code)]
pub(crate) const WINDOWS_REPLACE_BACKUP_TIMEOUT: Duration = Duration::from_millis(500);

/// Initial backoff pause between Windows rename retries.
#[allow(dead_code)]
pub(crate) const WINDOWS_INITIAL_BACKOFF: Duration = Duration::from_millis(10);

/// Maximum backoff pause between Windows rename retries.
#[allow(dead_code)]
pub(crate) const WINDOWS_MAX_BACKOFF: Duration = Duration::from_millis(100);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling atomic file writes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WriteOptions {
    /// Unix permission bits (for example `0o600` or `0o644`) to apply when creating a new file.
    ///
    /// When the target file already exists, its existing permissions are preserved instead unless
    /// [`WriteOptions::force_mode`] is `true`, so atomic rewrites never widen or alter permissions
    /// unexpectedly. Ignored on Windows.
    pub mode: Option<u32>,
    /// When `true` and [`WriteOptions::mode`] is `Some`, apply `mode` on Unix even when replacing
    /// an existing file (used for security-sensitive files such as `authorized_keys` that must
    /// stay `0o600`). Ignored on Windows.
    pub force_mode: bool,
    /// When `true`, create the target exclusively and fail with [`OsError::AlreadyExists`] if it
    /// already exists instead of replacing it.
    ///
    /// Commits atomically via the kernel's exclusive rename (`renameat2(RENAME_NOREPLACE)` on
    /// Linux, `renamex_np(RENAME_EXCL)` on macOS, `MoveFileExW` without
    /// `MOVEFILE_REPLACE_EXISTING` on Windows), falling back to `hard_link` + unlink only when the
    /// exclusive rename is unsupported by the filesystem. If neither atomic primitive is
    /// supported, returns [`OsError::Unsupported`] rather than falling back to a replacing rename.
    pub no_replace: bool,
    /// When `true`, skip `sync_all()` on the temporary file and parent directory while keeping
    /// sibling temporary staging and atomic rename. Intended strictly for regenerable caches
    /// (such as thumbnail and audio-tag caches) where concurrent readers must never observe
    /// partial bytes, but durability across power loss is not required.
    pub no_sync: bool,
}

impl WriteOptions {
    /// Create options requesting a specific Unix mode for newly created files.
    pub fn with_mode(mode: u32) -> Self {
        Self {
            mode: Some(mode),
            force_mode: false,
            no_replace: false,
            no_sync: false,
        }
    }

    /// Create options requesting exclusive file creation (`no_replace = true`).
    pub fn create_new() -> Self {
        Self {
            mode: None,
            force_mode: false,
            no_replace: true,
            no_sync: false,
        }
    }

    /// Set the Unix permission mode applied to newly created files.
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Apply [`WriteOptions::mode`] on Unix even when replacing an existing file.
    pub fn force_mode(mut self, force_mode: bool) -> Self {
        self.force_mode = force_mode;
        self
    }

    /// Require that the target path does not already exist.
    pub fn no_replace(mut self, no_replace: bool) -> Self {
        self.no_replace = no_replace;
        self
    }

    /// Skip `fsync` on the staged file and parent directory (regenerable caches only).
    pub fn no_sync(mut self, no_sync: bool) -> Self {
        self.no_sync = no_sync;
        self
    }
}

/// Write `bytes` to `path` atomically.
///
/// The data is written to a temporary file in the same directory, flushed and synced to disk,
/// and renamed over `path`. If any step fails, the temporary file is removed and `path` is
/// left untouched.
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8], options: WriteOptions) -> Result<()> {
    let mut cursor = io::Cursor::new(bytes);
    write_atomic_from_reader(path, &mut cursor, options)?;
    Ok(())
}

/// Persist private sync state with a write-through rename on Windows. Ordinary writes,
/// including regenerable caches, retain their existing rename and retry behavior.
///
/// `durable` is `false` only for a sync folder a test opened without disk flushes.
pub fn write_sync_state(path: impl AsRef<Path>, bytes: &[u8], durable: bool) -> Result<()> {
    #[cfg(windows)]
    let commit = platform::replace_write_through;
    #[cfg(not(windows))]
    let commit = replace_file_impl;
    write_atomic_from_reader_prepared(
        path,
        &mut io::Cursor::new(bytes),
        WriteOptions::with_mode(0o600).no_sync(!durable),
        None,
        |_| Ok(()),
        File::sync_all,
        commit,
    )?;
    Ok(())
}

/// Write `bytes` to `path` atomically, running `prepare` on the closed, synced sibling temporary
/// file immediately before renaming it into place.
///
/// Used when platform-specific metadata (such as a Windows ACL) must be applied to the staged file
/// before it becomes visible at `path`. If `prepare` fails, the temporary file is removed and
/// `path` is left untouched.
pub fn write_atomic_prepared<F>(
    path: impl AsRef<Path>,
    bytes: &[u8],
    options: WriteOptions,
    prepare: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let mut cursor = io::Cursor::new(bytes);
    write_atomic_from_reader_prepared(
        path,
        &mut cursor,
        options,
        None,
        prepare,
        File::sync_all,
        replace_file_impl,
    )?;
    Ok(())
}

/// Stream all bytes from `reader` into `path` atomically, returning the number of bytes written.
///
/// If reading, writing, syncing, or renaming fails, the temporary file is removed and the
/// target path is never left partially written.
pub fn write_atomic_from_reader<R: Read>(
    path: impl AsRef<Path>,
    reader: &mut R,
    options: WriteOptions,
) -> Result<u64> {
    write_atomic_from_reader_prepared(
        path,
        reader,
        options,
        None,
        |_| Ok(()),
        File::sync_all,
        replace_file_impl,
    )
}

/// Takes the rights of others from a temporary file while it is still empty.
pub(crate) type TakeFromOthers = fn(&File) -> io::Result<()>;

/// Stream all bytes from `reader` into `path` atomically, as [`write_atomic_from_reader`] does, but
/// through a temporary file that no other account can open at any moment: it is empty and closed to
/// every other handle until `take_from_others` is done.
pub(crate) fn write_atomic_secret<R: Read>(
    path: &Path,
    reader: &mut R,
    options: WriteOptions,
    take_from_others: TakeFromOthers,
) -> Result<u64> {
    write_atomic_from_reader_prepared(
        path,
        reader,
        options,
        Some(take_from_others),
        |_| Ok(()),
        File::sync_all,
        replace_file_impl,
    )
}

fn write_atomic_from_reader_prepared<R: Read, F>(
    path: impl AsRef<Path>,
    reader: &mut R,
    options: WriteOptions,
    take_from_others: Option<TakeFromOthers>,
    prepare: F,
    sync: fn(&File) -> io::Result<()>,
    commit: fn(&Path, &Path) -> Result<()>,
) -> Result<u64>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let target = path.as_ref();
    let (parent, existing_meta) = inspect_target(target, options.no_replace)?;
    let secret = take_from_others.is_some();
    let (mut file, mut guard) =
        create_sibling_temp(parent, target, existing_meta.as_ref(), options, secret)?;
    if let Some(take_from_others) = take_from_others {
        take_from_others(&file).map_err(|err| {
            OsError::from_io(
                format!(
                    "cannot take the temporary file for {} from other accounts",
                    target.display()
                ),
                err,
            )
        })?;
    }

    let written = io::copy(reader, &mut file).map_err(|err| {
        OsError::from_io(
            format!("failed writing temporary file for {}", target.display()),
            err,
        )
    })?;
    file.flush().map_err(|err| {
        OsError::from_io(
            format!("failed flushing temporary file for {}", target.display()),
            err,
        )
    })?;
    if !options.no_sync {
        sync(&file).map_err(|err| {
            OsError::from_io(
                format!("failed syncing temporary file for {}", target.display()),
                err,
            )
        })?;
    }

    apply_final_permissions(&file, existing_meta.as_ref(), options, target)?;

    // Drop the open file handle before running `prepare` or committing so Windows does not reject
    // ACL updates or rename/link.
    drop(file);

    prepare(&guard.path)?;

    if options.no_replace {
        commit_exclusive(&mut guard, target)?;
    } else {
        commit(&guard.path, target)?;
        guard.disarm();
    }
    if !options.no_sync {
        sync_parent_dir(parent);
    }
    Ok(written)
}

/// Stream all bytes from an async `reader` into `path` atomically, returning the bytes written.
///
/// Dropping or cancelling the returned future mid-stream removes the temporary sibling file
/// without modifying `path`.
pub async fn write_atomic_async<R>(
    path: impl AsRef<Path>,
    reader: &mut R,
    options: WriteOptions,
) -> Result<u64>
where
    R: AsyncRead + Unpin,
{
    let target = path.as_ref();
    let (parent, existing_meta) = inspect_target(target, options.no_replace)?;
    let (std_file, mut guard) =
        create_sibling_temp(parent, target, existing_meta.as_ref(), options, false)?;

    let mut async_file = tokio::fs::File::from_std(std_file);
    let written = tokio::io::copy(reader, &mut async_file)
        .await
        .map_err(|err| {
            OsError::from_io(
                format!("failed writing temporary file for {}", target.display()),
                err,
            )
        })?;
    async_file.flush().await.map_err(|err| {
        OsError::from_io(
            format!("failed flushing temporary file for {}", target.display()),
            err,
        )
    })?;
    if !options.no_sync {
        async_file.sync_all().await.map_err(|err| {
            OsError::from_io(
                format!("failed syncing temporary file for {}", target.display()),
                err,
            )
        })?;
    }

    let std_file = async_file.into_std().await;
    apply_final_permissions(&std_file, existing_meta.as_ref(), options, target)?;
    drop(std_file);

    if options.no_replace {
        commit_exclusive_async(&mut guard, target).await?;
    } else {
        replace_file_async(&guard.path, target).await?;
        guard.disarm();
    }

    if !options.no_sync {
        let parent_owned = parent.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || sync_parent_dir(&parent_owned)).await;
    }
    Ok(written)
}

/// Platform-independent filesystem identity of an inode/file object on a single machine.
///
/// On Unix, `(dev, ino)` are `st_dev` and `st_ino` and `nlink` is `st_nlink`. On Windows, `dev`
/// is the volume serial number, `ino` is the 64-bit NTFS/ReFS file index, and `nlink` is
/// `nNumberOfLinks` from `GetFileInformationByHandle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    /// Device or volume identifier.
    pub dev: u64,
    /// Inode number or 64-bit Windows file index.
    pub ino: u64,
    /// Hard-link count reported by the filesystem.
    pub nlink: u64,
}

impl FileIdentity {
    /// Returns `true` when both identities denote the exact same file object on this machine.
    pub fn same_file(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

/// Returns the [`FileIdentity`] of `path`, following any final symbolic link.
pub fn file_identity(path: impl AsRef<Path>) -> io::Result<FileIdentity> {
    file_identity_path_impl(path.as_ref(), true)
}

/// Returns the [`FileIdentity`] of `path` without following a final symbolic link.
pub fn symlink_file_identity(path: impl AsRef<Path>) -> io::Result<FileIdentity> {
    file_identity_path_impl(path.as_ref(), false)
}

/// Returns the [`FileIdentity`] of an already-open [`File`] handle.
pub fn file_identity_from_file(file: &File) -> io::Result<FileIdentity> {
    file_identity_handle_impl(file)
}

#[cfg(unix)]
fn file_identity_path_impl(path: &Path, follow_symlinks: bool) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = if follow_symlinks {
        fs::metadata(path)?
    } else {
        fs::symlink_metadata(path)?
    };
    Ok(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
    })
}

#[cfg(unix)]
fn file_identity_handle_impl(file: &File) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
    })
}

#[cfg(windows)]
fn file_identity_path_impl(path: &Path, follow_symlinks: bool) -> io::Result<FileIdentity> {
    let (dev, ino, nlink) = crate::win_proc::file_identity_by_path(path, follow_symlinks)?;
    Ok(FileIdentity { dev, ino, nlink })
}

#[cfg(windows)]
fn file_identity_handle_impl(file: &File) -> io::Result<FileIdentity> {
    let (dev, ino, nlink) = crate::win_proc::file_identity_by_handle(file)?;
    Ok(FileIdentity { dev, ino, nlink })
}

#[cfg(not(any(unix, windows)))]
fn file_identity_path_impl(_path: &Path, _follow_symlinks: bool) -> io::Result<FileIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is not supported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_identity_handle_impl(_file: &File) -> io::Result<FileIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is not supported on this platform",
    ))
}

/// Strong filesystem identity for claim and temporary-file ownership verification.
///
/// Extends `(dev, ino, nlink)` with the file's status-change time (`ctime`) and, where the
/// filesystem reports it, creation/birth time (`btime`) so an inode number reused by a different
/// user file can never match an abandoned claim or temporary ownership record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileClaimIdentity {
    /// Device or volume identifier.
    pub dev: u64,
    /// Inode number or 64-bit Windows file index.
    pub ino: u64,
    /// Hard-link count reported by the filesystem.
    pub nlink: u64,
    /// Status-change timestamp seconds relative to Unix epoch (last-write on Windows).
    pub ctime_secs: i64,
    /// Status-change timestamp subsecond nanoseconds (`0..1_000_000_000`).
    pub ctime_nanos: u32,
    /// Birth/creation timestamp seconds relative to Unix epoch when available.
    pub btime_secs: Option<i64>,
    /// Birth/creation timestamp subsecond nanoseconds when available.
    pub btime_nanos: Option<u32>,
}

impl FileClaimIdentity {
    /// Returns `true` when `self` matches an unmodified 0-byte claim or probe recorded as
    /// `recorded`: same `(dev, ino)`, same `ctime`, and same `btime`.
    pub fn matches_unmodified(&self, recorded: &Self) -> bool {
        self.dev == recorded.dev
            && self.ino == recorded.ino
            && self.ctime_secs == recorded.ctime_secs
            && self.ctime_nanos == recorded.ctime_nanos
            && self.btime_secs == recorded.btime_secs
            && self.btime_nanos == recorded.btime_nanos
    }

    /// Returns `true` when `self` matches a writable owned temporary recorded at creation time as
    /// `recorded`: same `(dev, ino)`, identical `btime` (both `Some` and equal, or both `None`),
    /// and `ctime` never earlier than when Legion created the temporary.
    pub fn matches_written_temp(&self, recorded: &Self) -> bool {
        self.dev == recorded.dev
            && self.ino == recorded.ino
            && self.btime_secs == recorded.btime_secs
            && self.btime_nanos == recorded.btime_nanos
            && (self.ctime_secs, self.ctime_nanos) >= (recorded.ctime_secs, recorded.ctime_nanos)
    }
}

/// Returns the [`FileClaimIdentity`] of `path` without following a final symbolic link.
pub fn symlink_claim_identity(path: impl AsRef<Path>) -> io::Result<FileClaimIdentity> {
    claim_identity_path_impl(path.as_ref())
}

/// Returns the [`FileClaimIdentity`] of an already-open [`File`] handle.
pub fn claim_identity_from_file(file: &File) -> io::Result<FileClaimIdentity> {
    claim_identity_handle_impl(file)
}

#[cfg(unix)]
fn system_time_to_unix_pair(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (
            i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            d.subsec_nanos(),
        ),
        Err(err) => {
            let d = err.duration();
            let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            if d.subsec_nanos() == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

/// `born` is asked when the standard library does not know when the file was created.
#[cfg(unix)]
fn claim_identity_from_unix_meta(
    meta: &Metadata,
    born: impl FnOnce() -> Option<(i64, u32)>,
) -> FileClaimIdentity {
    use std::os::unix::fs::MetadataExt;
    let btime = meta.created().ok().map(system_time_to_unix_pair);
    let btime = btime.or_else(born);
    FileClaimIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
        ctime_secs: meta.ctime(),
        ctime_nanos: u32::try_from(meta.ctime_nsec()).unwrap_or(0),
        btime_secs: btime.map(|(s, _)| s),
        btime_nanos: btime.map(|(_, ns)| ns),
    }
}

/// When the file `meta` is of was created, unless `path` names another one by now.
#[cfg(target_os = "linux")]
fn born(
    meta: &Metadata,
    dir: std::ffi::c_int,
    path: &Path,
    flags: std::ffi::c_int,
) -> Option<(i64, u32)> {
    use std::os::unix::fs::MetadataExt;
    crate::file_id::statx_birth(dir, path, flags)
        .filter(|born| born.ino == meta.ino())
        .map(|born| (born.secs, born.nanos))
}

#[cfg(target_os = "linux")]
fn claim_identity_path_impl(path: &Path) -> io::Result<FileClaimIdentity> {
    let meta = fs::symlink_metadata(path)?;
    Ok(claim_identity_from_unix_meta(&meta, || {
        born(&meta, libc::AT_FDCWD, path, libc::AT_SYMLINK_NOFOLLOW)
    }))
}

#[cfg(target_os = "linux")]
fn claim_identity_handle_impl(file: &File) -> io::Result<FileClaimIdentity> {
    use std::os::fd::AsRawFd;
    let meta = file.metadata()?;
    Ok(claim_identity_from_unix_meta(&meta, || {
        born(&meta, file.as_raw_fd(), Path::new(""), libc::AT_EMPTY_PATH)
    }))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn claim_identity_path_impl(path: &Path) -> io::Result<FileClaimIdentity> {
    let meta = fs::symlink_metadata(path)?;
    Ok(claim_identity_from_unix_meta(&meta, || None))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn claim_identity_handle_impl(file: &File) -> io::Result<FileClaimIdentity> {
    let meta = file.metadata()?;
    Ok(claim_identity_from_unix_meta(&meta, || None))
}

#[cfg(windows)]
fn claim_identity_path_impl(path: &Path) -> io::Result<FileClaimIdentity> {
    let (dev, ino, nlink, ctime_secs, ctime_nanos, btime_secs, btime_nanos) =
        crate::win_proc::file_claim_identity_by_path(path, false)?;
    Ok(FileClaimIdentity {
        dev,
        ino,
        nlink,
        ctime_secs,
        ctime_nanos,
        btime_secs,
        btime_nanos,
    })
}

#[cfg(windows)]
fn claim_identity_handle_impl(file: &File) -> io::Result<FileClaimIdentity> {
    let (dev, ino, nlink, ctime_secs, ctime_nanos, btime_secs, btime_nanos) =
        crate::win_proc::file_claim_identity_by_handle(file)?;
    Ok(FileClaimIdentity {
        dev,
        ino,
        nlink,
        ctime_secs,
        ctime_nanos,
        btime_secs,
        btime_nanos,
    })
}

#[cfg(not(any(unix, windows)))]
fn claim_identity_path_impl(_path: &Path) -> io::Result<FileClaimIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file claim identity is not supported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn claim_identity_handle_impl(_file: &File) -> io::Result<FileClaimIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file claim identity is not supported on this platform",
    ))
}

/// Outcome of a kernel exclusive-rename attempt ([`rename_no_replace`]).
#[derive(Debug)]
pub enum RenameNoReplaceError {
    /// Destination path already exists and was left untouched.
    AlreadyExists,
    /// Kernel or filesystem does not support no-replace rename.
    Unsupported,
    /// Another I/O or permission error occurred.
    Io(io::Error),
}

/// Atomically renames `from` to `to` only when `to` does not exist.
///
/// Uses `renameat2(RENAME_NOREPLACE)` on Linux and Android, `renamex_np(RENAME_EXCL)` on macOS, and
/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on Windows. Never falls back to a replacing
/// rename or hard links.
pub fn rename_no_replace(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> std::result::Result<(), RenameNoReplaceError> {
    match rename_exclusive_impl(from.as_ref(), to.as_ref()) {
        Ok(()) => Ok(()),
        Err(ExclusiveRenameError::AlreadyExists) => Err(RenameNoReplaceError::AlreadyExists),
        Err(ExclusiveRenameError::Unsupported) => Err(RenameNoReplaceError::Unsupported),
        Err(ExclusiveRenameError::Io(err)) => Err(RenameNoReplaceError::Io(err)),
    }
}

/// Why [`move_no_replace`] did not move.
#[derive(Debug)]
pub enum MoveNoReplaceError {
    /// Something is at the destination. Nothing was changed.
    AlreadyExists,
    /// The source was replaced while it was being moved, so both were kept: what was moved is at
    /// the destination, and what took its place is still at the source.
    Changed,
    /// The file system offers no way to move without replacing. Nothing was changed.
    Unsupported,
    /// Another I/O or permission error occurred.
    Io(io::Error),
}

/// Moves `from` to `to` on one file system without ever replacing an entry at `to`.
///
/// Tries [`rename_no_replace`] first. Where the file system lacks it (on Unix only, for example
/// some FUSE and network mounts), a file, symbolic link or other non-directory is moved by
/// hard-linking it at `to` and then unlinking `from`, and a directory by claiming `to` with a new
/// empty directory and renaming over that claim. The link fails if `to` exists, and a rename onto
/// a directory fails unless it is empty, so the most this can ever replace is an empty directory.
///
/// Returns [`MoveNoReplaceError::AlreadyExists`] when `to` exists and was left untouched, and
/// [`MoveNoReplaceError::Unsupported`] when the file system offers neither a no-replace rename
/// nor hard links, leaving the choice to the caller. Moving between two file systems fails with
/// an [`MoveNoReplaceError::Io`] error of kind [`io::ErrorKind::CrossesDevices`].
pub fn move_no_replace(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> std::result::Result<(), MoveNoReplaceError> {
    let (from, to) = (from.as_ref(), to.as_ref());
    match rename_no_replace(from, to) {
        Ok(()) => Ok(()),
        Err(RenameNoReplaceError::AlreadyExists) => Err(MoveNoReplaceError::AlreadyExists),
        Err(RenameNoReplaceError::Io(err)) => Err(MoveNoReplaceError::Io(err)),
        Err(RenameNoReplaceError::Unsupported) => move_no_replace_fallback(from, to, || {}),
    }
}

/// `between` runs once the new name exists and before the old one is let go, so a test can
/// change things at exactly that moment.
#[cfg(unix)]
fn move_no_replace_fallback(
    from: &Path,
    to: &Path,
    between: impl FnOnce(),
) -> std::result::Result<(), MoveNoReplaceError> {
    let meta = fs::symlink_metadata(from).map_err(MoveNoReplaceError::Io)?;
    if meta.is_dir() {
        move_dir_over_claim(from, &meta, to, between)
    } else {
        move_by_hard_link(from, to, between)
    }
}

#[cfg(unix)]
fn move_dir_over_claim(
    from: &Path,
    from_meta: &Metadata,
    to: &Path,
    between: impl FnOnce(),
) -> std::result::Result<(), MoveNoReplaceError> {
    use std::os::unix::fs::MetadataExt;

    let refused = |errno| Err(MoveNoReplaceError::Io(io::Error::from_raw_os_error(errno)));
    let parent_of = |path: &Path| match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    // Refuse before claiming anything what the kernel's rename would refuse: a mount point is
    // busy, another file system is a cross-device move, and a folder cannot go inside itself.
    let from_parent = fs::metadata(parent_of(from)).map_err(MoveNoReplaceError::Io)?;
    if from_meta.dev() != from_parent.dev() {
        return refused(libc::EBUSY);
    }
    let to_parent_path = parent_of(to);
    let to_parent = fs::metadata(&to_parent_path).map_err(MoveNoReplaceError::Io)?;
    if from_meta.dev() != to_parent.dev() {
        return refused(libc::EXDEV);
    }
    if let (Ok(from_real), Ok(to_parent_real)) =
        (fs::canonicalize(from), fs::canonicalize(&to_parent_path))
        && to_parent_real.starts_with(&from_real)
    {
        return refused(libc::EINVAL);
    }

    match fs::create_dir(to) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(MoveNoReplaceError::AlreadyExists);
        }
        Err(err) => return Err(MoveNoReplaceError::Io(err)),
    }
    let claim = symlink_claim_identity(to).map_err(MoveNoReplaceError::Io)?;
    between();
    let Err(err) = fs::rename(from, to) else {
        return Ok(());
    };
    // Something was put into the claim, and the claim is someone else's to clear now.
    let in_use = matches!(err.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST));
    let ours =
        !in_use && symlink_claim_identity(to).is_ok_and(|now| now.matches_unmodified(&claim));
    if ours {
        // A small window remains between that look and this removal, but `remove_dir` only ever
        // removes an empty folder.
        let _ = fs::remove_dir(to);
        return Err(MoveNoReplaceError::Io(err));
    }
    if in_use || fs::symlink_metadata(to).is_ok() {
        Err(MoveNoReplaceError::AlreadyExists)
    } else {
        Err(MoveNoReplaceError::Io(err))
    }
}

#[cfg(unix)]
fn move_by_hard_link(
    from: &Path,
    to: &Path,
    between: impl FnOnce(),
) -> std::result::Result<(), MoveNoReplaceError> {
    use std::os::unix::fs::MetadataExt;

    match fs::hard_link(from, to) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(MoveNoReplaceError::AlreadyExists);
        }
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            return Err(MoveNoReplaceError::Io(err));
        }
        // EPERM is how Linux says that a file system has no hard links, or that
        // `fs.protected_hardlinks` forbids this one.
        Err(err) if is_hard_link_unsupported(&err) || err.raw_os_error() == Some(libc::EPERM) => {
            return Err(MoveNoReplaceError::Unsupported);
        }
        Err(err) => return Err(MoveNoReplaceError::Io(err)),
    }
    between();
    // Let go of the old name only while it still leads to the linked file and that file has a
    // second name. A program may have saved a new file under the old name in the meantime, for
    // example by renaming over it, and that file must stay. POSIX has no unlink by inode, so a
    // small window remains between this look and the unlink.
    let current = match fs::symlink_metadata(from) {
        Ok(meta) => meta,
        // Someone else already let go of the old name; the file is at `to` as asked.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(MoveNoReplaceError::Io(err)),
    };
    let still_linked = fs::symlink_metadata(to).is_ok_and(|linked| {
        linked.dev() == current.dev() && linked.ino() == current.ino() && current.nlink() >= 2
    });
    if !still_linked {
        if fs::symlink_metadata(to).is_err() {
            // Something removed the new name, not the old one: the file stays where it was.
            return Err(MoveNoReplaceError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} was not moved: its new name {} was removed during the move, so it stayed where it was",
                    from.display(),
                    to.display()
                ),
            )));
        }
        return Err(MoveNoReplaceError::Changed);
    }
    // Both names lead to the file now, so a failure here loses nothing.
    match fs::remove_file(from) {
        Ok(()) => Ok(()),
        // Someone else let go of the old name in the meantime; the file is at `to` as asked.
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(MoveNoReplaceError::Io(io::Error::new(
            err.kind(),
            format!(
                "{} is now also at {}, but its old name could not be removed: {err}",
                from.display(),
                to.display()
            ),
        ))),
    }
}

#[cfg(not(unix))]
fn move_no_replace_fallback(
    _from: &Path,
    _to: &Path,
    _between: impl FnOnce(),
) -> std::result::Result<(), MoveNoReplaceError> {
    Err(MoveNoReplaceError::Unsupported)
}

/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` refuses a directory in the way with
/// ERROR_ACCESS_DENIED (5) rather than ERROR_ALREADY_EXISTS (183). When something is at the
/// target, report it as there: a no-replace move cannot succeed then, so the error must neither be
/// retried nor be taken for a permission problem.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_existing_target_error(
    err: io::Error,
    target_exists: impl FnOnce() -> bool,
) -> io::Error {
    if err.raw_os_error() == Some(5) && target_exists() {
        io::Error::from_raw_os_error(183)
    } else {
        err
    }
}

/// Atomically replace `to` with `from`.
///
/// On Windows, retries `PermissionDenied` and sharing/lock violations with short backoff for up
/// to three seconds so transient holds by antivirus scanners or indexers do not fail writes.
/// Never deletes `to` before renaming.
pub fn replace_file(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    replace_file_impl(from.as_ref(), to.as_ref())
}

/// Async variant of [`replace_file`] that yields to the Tokio timer between Windows retries.
pub async fn replace_file_async(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    replace_file_async_impl(from.as_ref(), to.as_ref()).await
}

/// Atomically rename `from` to `to`, refusing to replace an existing entry at `to`, with a
/// `hard_link` + unlink fallback when the filesystem reports that exclusive rename is unsupported.
///
/// Uses the kernel's exclusive rename (`renameat2(RENAME_NOREPLACE)` on Linux,
/// `renamex_np(RENAME_EXCL)` on macOS, `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on
/// Windows), falling back to `hard_link` + unlink only when the filesystem reports that
/// exclusive rename is unsupported. Returns [`OsError::AlreadyExists`] if `to` already exists
/// and [`OsError::Unsupported`] if neither atomic primitive is supported.
pub fn rename_no_replace_or_link(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    #[cfg(windows)]
    let rename = platform::rename_exclusive_write_through;
    #[cfg(not(windows))]
    let rename = rename_exclusive_impl;
    commit_exclusive_with_ops(
        || rename(from, to),
        || fs::hard_link(from, to),
        || {
            let _ = fs::remove_file(from);
        },
        from,
        to,
    )
}

/// Atomically exchange two existing filesystem entries `a` and `b`.
///
/// Uses `renameat2(RENAME_EXCHANGE)` on Linux and `renamex_np(RENAME_SWAP)` on macOS. Returns
/// [`OsError::Unsupported`] on filesystems or operating systems without atomic swap support so
/// callers can fall back to [`replace_with_backup`] or claim-then-rename.
pub fn exchange_files(a: impl AsRef<Path>, b: impl AsRef<Path>) -> Result<()> {
    exchange_files_impl(a.as_ref(), b.as_ref())
}

/// Atomically replace existing `target` with `staged`, moving the previous contents of `target`
/// to `backup` in one OS operation.
///
/// Uses `ReplaceFileW` on Windows (retrying transient sharing violations) and returns
/// [`OsError::Unsupported`] on Unix where callers use [`exchange_files`] or claim-then-rename.
pub fn replace_with_backup(
    staged: impl AsRef<Path>,
    target: impl AsRef<Path>,
    backup: impl AsRef<Path>,
) -> Result<()> {
    replace_with_backup_impl(staged.as_ref(), target.as_ref(), backup.as_ref())
}

/// Returns a local filesystem change fingerprint for `path` / `meta` to detect same-size,
/// same-mtime overwrites or renames without re-hashing unchanged files.
///
/// On Unix, hashes `(dev, ino, ctime, ctime_nsec)`. On Windows, queries NTFS `FileBasicInfo`
/// (`ChangeTime`) and `FileIdInfo` (`VolumeSerialNumber`, `FileId`) via
/// `GetFileInformationByHandleEx` (falling back to `GetFileInformationByHandle` on volumes without
/// 128-bit file IDs).
pub fn file_change_id(path: impl AsRef<Path>, meta: &Metadata) -> Option<u64> {
    file_change_id_impl(path.as_ref(), meta)
}

/// Returns the available free space in bytes for the filesystem containing `path` (or its nearest
/// existing ancestor directory), respecting per-user quotas where the OS reports them.
pub fn available_space(path: impl AsRef<Path>) -> Result<u64> {
    let target = nearest_existing_dir(path.as_ref())?;
    available_space_impl(&target)
}

/// Returns `true` when `a` and `b` (resolved to their nearest existing ancestor directories)
/// reside on the same filesystem / volume so atomic renames between them do not fail with
/// cross-device errors (`EXDEV` / `ERROR_NOT_SAME_DEVICE`).
pub fn same_device(a: impl AsRef<Path>, b: impl AsRef<Path>) -> Result<bool> {
    let dir_a = nearest_existing_dir(a.as_ref())?;
    let dir_b = nearest_existing_dir(b.as_ref())?;
    same_device_impl(&dir_a, &dir_b)
}

fn nearest_existing_dir(path: &Path) -> Result<PathBuf> {
    let mut cur = path;
    loop {
        match fs::metadata(cur) {
            Ok(meta) if meta.is_dir() => return Ok(cur.to_path_buf()),
            Ok(_) => {
                if let Some(parent) = cur.parent()
                    && !parent.as_os_str().is_empty()
                {
                    return Ok(parent.to_path_buf());
                }
                return Ok(PathBuf::from("."));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = cur.parent()
                    && !parent.as_os_str().is_empty()
                {
                    cur = parent;
                    continue;
                }
                return Err(OsError::from_io(
                    format!("cannot locate existing ancestor for {}", path.display()),
                    err,
                ));
            }
            Err(err) => {
                return Err(OsError::from_io(
                    format!("cannot inspect {}", cur.display()),
                    err,
                ));
            }
        }
    }
}

/// RAII guard that unlinks the temporary sibling file unless [`TempFileGuard::disarm`] is called.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn inspect_target(target: &Path, no_replace: bool) -> Result<(&Path, Option<Metadata>)> {
    let parent = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if no_replace {
        // Check symlink_metadata so even a dangling symlink counts as an existing target and is
        // refused before creating a temporary file.
        match fs::symlink_metadata(target) {
            Ok(_) => {
                return Err(OsError::AlreadyExists {
                    path: target.to_path_buf(),
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((parent, None)),
            Err(err) => {
                return Err(OsError::from_io(
                    format!("cannot inspect {}", target.display()),
                    err,
                ));
            }
        }
    }
    let existing_meta = match fs::metadata(target) {
        Ok(meta) => {
            if meta.is_dir() {
                return Err(OsError::InvalidArgument {
                    detail: format!("target path is a directory: {}", target.display()),
                });
            }
            Some(meta)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(OsError::from_io(
                format!("cannot inspect {}", target.display()),
                err,
            ));
        }
    };
    Ok((parent, existing_meta))
}

/// Outcome of the platform's kernel exclusive-rename primitive. It is not used on iOS, where the
/// fallback always runs.
#[cfg_attr(target_os = "ios", allow(dead_code))]
pub(crate) enum ExclusiveRenameError {
    /// Target path already exists.
    AlreadyExists,
    /// Kernel or filesystem does not support exclusive rename; hard-link fallback may be tried.
    Unsupported,
    /// Any other I/O or permission error (never triggers a fallback).
    Io(io::Error),
}

/// Atomically publish `guard.path` at `target` only if `target` does not yet exist.
///
/// Prefers the kernel's exclusive rename (`renameat2(RENAME_NOREPLACE)`, `renamex_np(RENAME_EXCL)`,
/// or `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`), falls back to `hard_link` + unlink ONLY
/// when exclusive rename is unsupported, and returns [`OsError::Unsupported`] rather than ever
/// replacing an existing file when neither atomic mechanism is available.
fn commit_exclusive(guard: &mut TempFileGuard, target: &Path) -> Result<()> {
    let from = guard.path.clone();
    commit_exclusive_with_ops(
        || rename_exclusive_impl(&from, target),
        || fs::hard_link(&from, target),
        || {
            let _ = fs::remove_file(&from);
        },
        &from,
        target,
    )?;
    guard.disarm();
    Ok(())
}

async fn commit_exclusive_async(guard: &mut TempFileGuard, target: &Path) -> Result<()> {
    let from = guard.path.clone();
    match rename_exclusive_async_impl(&from, target).await {
        Ok(()) => {
            guard.disarm();
            Ok(())
        }
        Err(ExclusiveRenameError::AlreadyExists) => Err(OsError::AlreadyExists {
            path: target.to_path_buf(),
        }),
        Err(ExclusiveRenameError::Io(err)) => Err(OsError::from_io(
            format!("cannot rename {} to {}", from.display(), target.display()),
            err,
        )),
        Err(ExclusiveRenameError::Unsupported) => {
            commit_via_hard_link(
                || fs::hard_link(&from, target),
                || {
                    let _ = fs::remove_file(&from);
                },
                &from,
                target,
            )?;
            guard.disarm();
            Ok(())
        }
    }
}

fn commit_exclusive_with_ops<FR, FL, FU>(
    rename_exclusive: FR,
    hard_link: FL,
    unlink_temp: FU,
    from: &Path,
    target: &Path,
) -> Result<()>
where
    FR: FnOnce() -> std::result::Result<(), ExclusiveRenameError>,
    FL: FnOnce() -> io::Result<()>,
    FU: FnOnce(),
{
    match rename_exclusive() {
        Ok(()) => Ok(()),
        Err(ExclusiveRenameError::AlreadyExists) => Err(OsError::AlreadyExists {
            path: target.to_path_buf(),
        }),
        Err(ExclusiveRenameError::Io(err)) => Err(OsError::from_io(
            format!("cannot rename {} to {}", from.display(), target.display()),
            err,
        )),
        Err(ExclusiveRenameError::Unsupported) => {
            commit_via_hard_link(hard_link, unlink_temp, from, target)
        }
    }
}

fn commit_via_hard_link<FL, FU>(
    hard_link: FL,
    unlink_temp: FU,
    from: &Path,
    target: &Path,
) -> Result<()>
where
    FL: FnOnce() -> io::Result<()>,
    FU: FnOnce(),
{
    match hard_link() {
        Ok(()) => {
            unlink_temp();
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(OsError::AlreadyExists {
            path: target.to_path_buf(),
        }),
        Err(err) if is_hard_link_unsupported(&err) => Err(OsError::Unsupported {
            detail: format!(
                "filesystem does not support atomic exclusive file creation for {}: {err}",
                target.display()
            ),
        }),
        Err(err) => Err(OsError::from_io(
            format!(
                "cannot link temporary file {} to {}",
                from.display(),
                target.display()
            ),
            err,
        )),
    }
}

fn is_hard_link_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        // Only true lack-of-support errnos (never EPERM/EDQUOT, which are real failures).
        #[allow(unreachable_patterns)]
        let unsupported = matches!(
            err.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::ENOTSUP | libc::ENOSYS | libc::EXDEV | libc::EMLINK)
        );
        unsupported
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SAME_DEVICE (17), ERROR_NOT_SUPPORTED (50).
        matches!(err.raw_os_error(), Some(1 | 17 | 50))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

#[cfg(any(unix, windows))]
fn rename_exclusive_impl(from: &Path, to: &Path) -> std::result::Result<(), ExclusiveRenameError> {
    platform::rename_exclusive(from, to)
}

#[cfg(not(any(unix, windows)))]
fn rename_exclusive_impl(
    _from: &Path,
    _to: &Path,
) -> std::result::Result<(), ExclusiveRenameError> {
    Err(ExclusiveRenameError::Unsupported)
}

#[cfg(any(unix, windows))]
async fn rename_exclusive_async_impl(
    from: &Path,
    to: &Path,
) -> std::result::Result<(), ExclusiveRenameError> {
    platform::rename_exclusive_async(from, to).await
}

#[cfg(not(any(unix, windows)))]
async fn rename_exclusive_async_impl(
    from: &Path,
    to: &Path,
) -> std::result::Result<(), ExclusiveRenameError> {
    rename_exclusive_impl(from, to)
}

#[cfg(any(unix, windows))]
fn exchange_files_impl(a: &Path, b: &Path) -> Result<()> {
    platform::exchange_files(a, b)
}

#[cfg(not(any(unix, windows)))]
fn exchange_files_impl(_a: &Path, _b: &Path) -> Result<()> {
    Err(OsError::Unsupported {
        detail: "atomic file exchange is not supported on this platform".to_string(),
    })
}

#[cfg(any(unix, windows))]
fn replace_with_backup_impl(staged: &Path, target: &Path, backup: &Path) -> Result<()> {
    platform::replace_with_backup(staged, target, backup)
}

#[cfg(not(any(unix, windows)))]
fn replace_with_backup_impl(_staged: &Path, _target: &Path, _backup: &Path) -> Result<()> {
    Err(OsError::Unsupported {
        detail: "replace_with_backup is not supported on this platform".to_string(),
    })
}

#[cfg(any(unix, windows))]
fn file_change_id_impl(path: &Path, meta: &Metadata) -> Option<u64> {
    platform::file_change_id(path, meta)
}

#[cfg(not(any(unix, windows)))]
fn file_change_id_impl(_path: &Path, _meta: &Metadata) -> Option<u64> {
    None
}

#[cfg(any(unix, windows))]
fn available_space_impl(dir: &Path) -> Result<u64> {
    platform::available_space(dir)
}

#[cfg(not(any(unix, windows)))]
fn available_space_impl(_dir: &Path) -> Result<u64> {
    Err(OsError::Unsupported {
        detail: "available_space is not supported on this platform".to_string(),
    })
}

#[cfg(any(unix, windows))]
fn same_device_impl(a: &Path, b: &Path) -> Result<bool> {
    platform::same_device(a, b)
}

#[cfg(not(any(unix, windows)))]
fn same_device_impl(_a: &Path, _b: &Path) -> Result<bool> {
    Ok(true)
}

fn create_sibling_temp(
    parent: &Path,
    target: &Path,
    existing_meta: Option<&Metadata>,
    options: WriteOptions,
    secret: bool,
) -> Result<(File, TempFileGuard)> {
    let base_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    // When explicit permissions will be set (either preserving an existing file's mode or
    // applying options.mode), open the temp file restrictively first so there is no window where
    // contents are exposed wider than requested.
    let restrictive = existing_meta.is_some() || options.mode.is_some();

    for _ in 0..64 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.legion-tmp-{pid}-{seq}-{nanos}"));
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        configure_temp_open(&mut open, restrictive, secret);

        match open.open(&candidate) {
            Ok(file) => return Ok((file, TempFileGuard::new(candidate))),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(OsError::from_io(
                    format!("cannot create temporary file in {}", parent.display()),
                    err,
                ));
            }
        }
    }

    Err(OsError::Platform {
        detail: format!(
            "failed to allocate a unique temporary file name in {}",
            parent.display()
        ),
    })
}

#[cfg(any(unix, windows))]
fn configure_temp_open(open: &mut OpenOptions, restrictive: bool, secret: bool) {
    platform::configure_temp_open(open, restrictive, secret);
}

#[cfg(not(any(unix, windows)))]
fn configure_temp_open(_open: &mut OpenOptions, _restrictive: bool, _secret: bool) {}

#[cfg(any(unix, windows))]
fn apply_final_permissions(
    file: &File,
    existing_meta: Option<&Metadata>,
    options: WriteOptions,
    target: &Path,
) -> Result<()> {
    platform::apply_final_permissions(file, existing_meta, options, target)
}

#[cfg(not(any(unix, windows)))]
fn apply_final_permissions(
    _file: &File,
    _existing_meta: Option<&Metadata>,
    _options: WriteOptions,
    _target: &Path,
) -> Result<()> {
    Ok(())
}

#[cfg(any(unix, windows))]
fn replace_file_impl(from: &Path, to: &Path) -> Result<()> {
    platform::replace_file(from, to)
}

#[cfg(not(any(unix, windows)))]
fn replace_file_impl(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|err| {
        OsError::from_io(
            format!("cannot rename {} to {}", from.display(), to.display()),
            err,
        )
    })
}

#[cfg(any(unix, windows))]
async fn replace_file_async_impl(from: &Path, to: &Path) -> Result<()> {
    platform::replace_file_async(from, to).await
}

#[cfg(not(any(unix, windows)))]
async fn replace_file_async_impl(from: &Path, to: &Path) -> Result<()> {
    replace_file_impl(from, to)
}

#[cfg(any(unix, windows))]
fn sync_parent_dir(parent: &Path) {
    platform::sync_parent_dir(parent);
}

#[cfg(not(any(unix, windows)))]
fn sync_parent_dir(_parent: &Path) {}

/// Return `true` when `err` represents a transient Windows sharing or permission conflict that
/// warrants retrying an atomic rename.
#[allow(dead_code)]
pub(crate) fn is_retryable_windows_replace_error(err: &io::Error) -> bool {
    // Win32 codes: ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32),
    // ERROR_LOCK_VIOLATION (33), ERROR_BUSY (170).
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 32 | 33 | 170))
}

fn retryable_sync_rename(err: &io::Error) -> bool {
    is_retryable_windows_replace_error(err)
        || err.kind() == io::ErrorKind::ResourceBusy
        || err.raw_os_error() == Some(303) // ERROR_DELETE_PENDING
}

/// Return `true` when `err` from `ReplaceFileW` is safe to retry in place without hiding a
/// partial-failure state.
///
/// Retries sharing/access errors and `ERROR_UNABLE_TO_REMOVE_REPLACED` (1175, where Windows
/// guarantees neither file has moved). Never retries `ERROR_UNABLE_TO_MOVE_REPLACEMENT` (1176)
/// or `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` (1177), because on 1177 the target has already been
/// moved to the backup path and retrying would fail with `ERROR_FILE_NOT_FOUND` and mask the
/// recovery state.
#[allow(dead_code)]
pub(crate) fn is_retryable_windows_replace_with_backup_error(err: &io::Error) -> bool {
    if matches!(err.raw_os_error(), Some(1176 | 1177)) {
        return false;
    }
    retryable_sync_rename(err) || err.raw_os_error() == Some(1175)
}

/// Retry `op` on retryable errors with capped exponential backoff until `timeout` elapses.
#[allow(dead_code)]
pub(crate) fn retry_sync_with_backoff<F, P>(
    mut op: F,
    mut is_retryable: P,
    timeout: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    P: FnMut(&io::Error) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut pause = initial_backoff;

    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) => {
                let now = Instant::now();
                if !is_retryable(&err) || now >= deadline {
                    return Err(err);
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(pause.min(remaining));
                pause = (pause * 2).min(max_backoff);
            }
        }
    }
}

/// Async counterpart of [`retry_sync_with_backoff`] using Tokio sleep between attempts.
#[allow(dead_code)]
pub(crate) async fn retry_async_with_backoff<F, P>(
    mut op: F,
    mut is_retryable: P,
    timeout: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    P: FnMut(&io::Error) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut pause = initial_backoff;

    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) => {
                let now = tokio::time::Instant::now();
                if !is_retryable(&err) || now >= deadline {
                    return Err(err);
                }
                let remaining = deadline.saturating_duration_since(now);
                tokio::time::sleep(pause.min(remaining)).await;
                pause = (pause * 2).min(max_backoff);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::ReadBuf;

    use super::*;

    /// Also in a program linked with musl, whose standard library does not know.
    #[cfg(unix)]
    #[test]
    fn a_file_is_known_by_when_it_was_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let file = File::create(&path).unwrap();
        let by_path = symlink_claim_identity(&path).unwrap();
        assert_eq!(claim_identity_from_file(&file).unwrap(), by_path);
        let born = by_path.btime_secs.zip(by_path.btime_nanos);
        let born = born.map(|(secs, nanos)| i128::from(secs) * 1_000_000_000 + i128::from(nanos));
        assert_eq!(born, crate::file_id::birth_time_nofollow(&path));
    }

    struct FailingReader {
        prefix: &'static [u8],
        sent: bool,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let n = self.prefix.len().min(buf.len());
                buf[..n].copy_from_slice(&self.prefix[..n]);
                return Ok(n);
            }
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated mid-stream failure",
            ))
        }
    }

    struct PendingAfterPrefixAsyncReader {
        prefix: &'static [u8],
        sent: bool,
    }

    impl AsyncRead for PendingAfterPrefixAsyncReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.sent {
                self.sent = true;
                let n = self.prefix.len().min(buf.remaining());
                buf.put_slice(&self.prefix[..n]);
                return Poll::Ready(Ok(()));
            }
            Poll::Pending
        }
    }

    fn list_dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(windows)]
    #[test]
    fn ordinary_write_keeps_an_open_reader_on_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings");
        fs::write(&path, b"before").unwrap();
        let mut reader = File::open(&path).unwrap();
        write_atomic(&path, b"after", WriteOptions::default()).unwrap();
        let mut previous = Vec::new();
        reader.read_to_end(&mut previous).unwrap();
        assert_eq!(previous, b"before");
        assert_eq!(fs::read(&path).unwrap(), b"after");
    }

    #[test]
    fn nothing_is_published_when_the_file_cannot_be_synced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mark");
        let err = write_atomic_from_reader_prepared(
            &path,
            &mut io::Cursor::new(b""),
            WriteOptions::default(),
            None,
            |_| Ok(()),
            |_| Err(io::Error::other("simulated sync failure")),
            |_, _| panic!("published before it was synced"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("simulated sync failure"), "{err}");
        assert!(list_dir_names(dir.path()).is_empty());
    }

    #[test]
    fn write_atomic_creates_and_replaces_without_leftover_temps() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");

        write_atomic(&target, b"first version\n", WriteOptions::default()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first version\n");
        assert_eq!(list_dir_names(dir.path()), vec!["config.toml"]);

        write_atomic(&target, b"second version\n", WriteOptions::default()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second version\n");
        assert_eq!(list_dir_names(dir.path()), vec!["config.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_sets_mode_for_new_file_and_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret.txt");

        write_atomic(&target, b"v1", WriteOptions::with_mode(0o600)).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Overwriting with a wider mode in options must preserve the existing target's 0o600 mode.
        write_atomic(&target, b"v2", WriteOptions::with_mode(0o644)).unwrap();
        let mode_after = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"v2");

        // force_mode tightens an existing permissive file atomically before renaming it in place.
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(
            &target,
            b"v3",
            WriteOptions::with_mode(0o600).force_mode(true),
        )
        .unwrap();
        let tightened = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(tightened, 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"v3");
    }

    #[test]
    fn write_atomic_prepared_runs_before_replace_and_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth");
        write_atomic(&target, b"before", WriteOptions::default()).unwrap();

        let err = write_atomic_prepared(&target, b"after", WriteOptions::default(), |temp| {
            assert_ne!(temp, target.as_path());
            assert_eq!(fs::read(temp).unwrap(), b"after");
            Err(OsError::Platform {
                detail: "acl failed".to_owned(),
            })
        })
        .unwrap_err();
        assert!(matches!(err, OsError::Platform { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"before");
        assert_eq!(list_dir_names(dir.path()), vec!["auth"]);

        let mut saw_temp = false;
        write_atomic_prepared(&target, b"after", WriteOptions::default(), |temp| {
            saw_temp = temp != target.as_path() && temp.exists();
            Ok(())
        })
        .unwrap();
        assert!(saw_temp);
        assert_eq!(fs::read(&target).unwrap(), b"after");
        assert_eq!(list_dir_names(dir.path()), vec!["auth"]);
    }

    #[test]
    fn failed_sync_stream_leaves_target_intact_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        write_atomic(&target, b"{\"ok\":true}", WriteOptions::default()).unwrap();

        let mut reader = FailingReader {
            prefix: b"partial data",
            sent: false,
        };
        let err =
            write_atomic_from_reader(&target, &mut reader, WriteOptions::default()).unwrap_err();
        assert!(matches!(err, OsError::Io { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"{\"ok\":true}");
        assert_eq!(list_dir_names(dir.path()), vec!["state.json"]);
    }

    #[tokio::test]
    async fn cancelled_async_stream_leaves_no_partial_or_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("streamed.bin");
        write_atomic(&target, b"original", WriteOptions::default()).unwrap();

        let mut reader = PendingAfterPrefixAsyncReader {
            prefix: b"half-written",
            sent: false,
        };
        let timed_out = tokio::time::timeout(
            Duration::from_millis(40),
            write_atomic_async(&target, &mut reader, WriteOptions::default()),
        )
        .await;
        assert!(timed_out.is_err());

        // Original content is untouched and no sibling temp file remains.
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(list_dir_names(dir.path()), vec!["streamed.bin"]);
    }

    #[tokio::test]
    async fn write_atomic_async_streams_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("async.txt");
        let payload = b"streamed asynchronously";
        let mut cursor = io::Cursor::new(payload.as_slice());

        let n = write_atomic_async(&target, &mut cursor, WriteOptions::default())
            .await
            .unwrap();
        assert_eq!(n, payload.len() as u64);
        assert_eq!(fs::read(&target).unwrap(), payload);
        assert_eq!(list_dir_names(dir.path()), vec!["async.txt"]);
    }

    #[test]
    fn retry_backoff_recovers_from_transient_permission_denied() {
        let mut attempts = 0usize;
        retry_sync_with_backoff(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "held by scanner",
                    ))
                } else {
                    Ok(())
                }
            },
            is_retryable_windows_replace_error,
            Duration::from_secs(60),
            Duration::from_millis(5),
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(attempts, 3);
    }

    #[test]
    fn retry_backoff_does_not_retry_non_sharing_errors() {
        let mut attempts = 0usize;
        let err = retry_sync_with_backoff(
            || {
                attempts += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "missing source"))
            },
            is_retryable_windows_replace_error,
            Duration::from_secs(1),
            Duration::from_millis(5),
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn replace_with_backup_retry_predicate_respects_replacefilew_partial_codes() {
        // Safe pre-move errors retry: sharing (32), lock (33), busy (170), delete-pending (303),
        // and ERROR_UNABLE_TO_REMOVE_REPLACED (1175).
        for code in [5, 32, 33, 170, 303, 1175] {
            let err = io::Error::from_raw_os_error(code);
            assert!(
                is_retryable_windows_replace_with_backup_error(&err),
                "expected Win32 code {code} to be retryable before target moves"
            );
        }
        // Partial-move states MUST NOT retry: ERROR_UNABLE_TO_MOVE_REPLACEMENT (1176) and
        // ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 (1177) must surface directly for caller recovery.
        for code in [1176, 1177] {
            let err = io::Error::from_raw_os_error(code);
            assert!(
                !is_retryable_windows_replace_with_backup_error(&err),
                "Win32 code {code} must not be blindly retried"
            );
        }
    }

    #[test]
    fn no_replace_creates_new_file_and_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("exclusive.json");

        write_atomic(&target, b"winner", WriteOptions::create_new()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"winner");
        assert_eq!(list_dir_names(dir.path()), vec!["exclusive.json"]);

        let err = write_atomic(&target, b"loser", WriteOptions::create_new()).unwrap_err();
        assert!(matches!(err, OsError::AlreadyExists { ref path } if path == &target));
        assert_eq!(fs::read(&target).unwrap(), b"winner");
        assert_eq!(list_dir_names(dir.path()), vec!["exclusive.json"]);
    }

    #[tokio::test]
    async fn no_replace_async_refuses_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("exclusive-async.txt");
        let mut c1 = io::Cursor::new(b"first".as_slice());
        write_atomic_async(&target, &mut c1, WriteOptions::create_new())
            .await
            .unwrap();

        let mut c2 = io::Cursor::new(b"second".as_slice());
        let err = write_atomic_async(&target, &mut c2, WriteOptions::create_new())
            .await
            .unwrap_err();
        assert!(matches!(err, OsError::AlreadyExists { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(list_dir_names(dir.path()), vec!["exclusive-async.txt"]);
    }

    #[test]
    fn no_replace_never_falls_back_to_overwrite_on_unsupported_or_error() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("tmp");
        let target = dir.path().join("target");
        fs::write(&from, b"new").unwrap();
        fs::write(&target, b"existing").unwrap();

        // 1. EPERM/EDQUOT on exclusive rename must return an error without trying hard_link.
        let mut link_called = false;
        let err = commit_exclusive_with_ops(
            || {
                Err(ExclusiveRenameError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "eperm",
                )))
            },
            || {
                link_called = true;
                Ok(())
            },
            || {},
            &from,
            &target,
        )
        .unwrap_err();
        assert!(!link_called);
        assert!(matches!(err, OsError::PermissionDenied { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"existing");

        // 2. Unsupported exclusive rename + unsupported hard_link returns OsError::Unsupported
        //    and leaves target untouched (never falls back to replacing rename).
        let err = commit_exclusive_with_ops(
            || Err(ExclusiveRenameError::Unsupported),
            || Err(io::Error::new(io::ErrorKind::Unsupported, "no hard_link")),
            || {},
            &from,
            &target,
        )
        .unwrap_err();
        assert!(matches!(err, OsError::Unsupported { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"existing");

        // 3. Unsupported exclusive rename falls back to hard_link when supported, unlinking temp.
        let mut unlinked = false;
        commit_exclusive_with_ops(
            || Err(ExclusiveRenameError::Unsupported),
            || Ok(()),
            || unlinked = true,
            &from,
            &target,
        )
        .unwrap();
        assert!(unlinked);

        // 4. Hard-link EPERM/EDQUOT is surfaced as PermissionDenied/Io, never misclassified as
        //    unsupported or silently overwritten.
        let err = commit_exclusive_with_ops(
            || Err(ExclusiveRenameError::Unsupported),
            || {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "eperm on link",
                ))
            },
            || {},
            &from,
            &target,
        )
        .unwrap_err();
        assert!(matches!(err, OsError::PermissionDenied { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"existing");
    }

    #[test]
    fn no_replace_allows_exactly_one_concurrent_creator() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("race.txt");
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|idx| {
                let target = target.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    write_atomic(
                        &target,
                        format!("writer-{idx}").as_bytes(),
                        WriteOptions::create_new(),
                    )
                })
            })
            .collect();

        let mut successes = 0usize;
        let mut already_exists = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(()) => successes += 1,
                Err(OsError::AlreadyExists { .. }) => already_exists += 1,
                Err(other) => panic!("unexpected error in exclusive create race: {other:?}"),
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(already_exists, threads - 1);
        assert_eq!(list_dir_names(dir.path()), vec!["race.txt"]);
    }

    #[test]
    fn no_sync_replaces_atomically_and_preserves_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cache.thumb");
        let opts = WriteOptions::with_mode(0o600).no_sync(true);

        write_atomic(&target, b"first-entry", opts).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first-entry");
        assert_eq!(list_dir_names(dir.path()), vec!["cache.thumb"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        write_atomic(&target, b"replaced-entry", opts).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replaced-entry");
        assert_eq!(list_dir_names(dir.path()), vec!["cache.thumb"]);
    }

    fn taken(result: std::result::Result<(), MoveNoReplaceError>) -> bool {
        matches!(result, Err(MoveNoReplaceError::AlreadyExists))
    }

    #[test]
    fn move_no_replace_moves_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("report.txt");
        fs::write(&file, b"report").unwrap();
        let moved = dir.path().join("moved.txt");
        move_no_replace(&file, &moved).unwrap();
        assert!(fs::symlink_metadata(&file).is_err());
        assert_eq!(fs::read(&moved).unwrap(), b"report");

        let folder = dir.path().join("Holiday");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("beach.jpg"), b"beach").unwrap();
        let moved_folder = dir.path().join("Archive");
        move_no_replace(&folder, &moved_folder).unwrap();
        assert!(fs::symlink_metadata(&folder).is_err());
        assert_eq!(fs::read(moved_folder.join("beach.jpg")).unwrap(), b"beach");
    }

    #[test]
    fn move_no_replace_leaves_an_existing_target_and_the_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("new.txt");
        let to = dir.path().join("old.txt");
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        assert!(taken(move_no_replace(&from, &to)));
        assert_eq!(fs::read(&from).unwrap(), b"new");
        assert_eq!(fs::read(&to).unwrap(), b"old");

        // A folder never replaces another folder, not even an empty one.
        let from_dir = dir.path().join("from-dir");
        let empty_dir = dir.path().join("empty-dir");
        fs::create_dir(&from_dir).unwrap();
        fs::write(from_dir.join("kept.txt"), b"kept").unwrap();
        fs::create_dir(&empty_dir).unwrap();
        assert!(taken(move_no_replace(&from_dir, &empty_dir)));
        assert_eq!(fs::read(from_dir.join("kept.txt")).unwrap(), b"kept");
        assert!(fs::read_dir(&empty_dir).unwrap().next().is_none());

        // A file never replaces a folder.
        assert!(taken(move_no_replace(&from, &empty_dir)));
        assert_eq!(fs::read(&from).unwrap(), b"new");
        assert!(fs::metadata(&empty_dir).unwrap().is_dir());
    }

    #[test]
    fn windows_access_denied_with_something_at_the_target_reads_as_existing() {
        let denied = || io::Error::from_raw_os_error(5);
        let mapped = windows_existing_target_error(denied(), || true);
        assert_eq!(mapped.raw_os_error(), Some(183));
        assert!(!is_retryable_windows_replace_error(&mapped));
        // A real refusal with nothing at the target stays what it was.
        assert_eq!(
            windows_existing_target_error(denied(), || false).raw_os_error(),
            Some(5)
        );
        assert_eq!(
            windows_existing_target_error(io::Error::from_raw_os_error(32), || true).raw_os_error(),
            Some(32)
        );
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_moves_a_symbolic_link_itself_and_counts_a_dangling_one_as_taken() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"target").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let dangling = dir.path().join("dangling");
        let nowhere = dir.path().join("nowhere");
        std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();

        assert!(taken(move_no_replace(&link, &dangling)));
        assert_eq!(fs::read_link(&dangling).unwrap(), nowhere);

        let moved = dir.path().join("moved-link");
        move_no_replace(&link, &moved).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(
            fs::symlink_metadata(&moved)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&moved).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"target");
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_links_files_and_claims_folders_without_replacing() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();

        // A file is linked at the new name and its old name removed: the same file, not a copy.
        let from = dir.path().join("a.txt");
        fs::write(&from, b"a").unwrap();
        let inode = fs::metadata(&from).unwrap().ino();
        let to = dir.path().join("b.txt");
        move_no_replace_fallback(&from, &to, || {}).unwrap();
        assert!(fs::symlink_metadata(&from).is_err());
        assert_eq!(fs::metadata(&to).unwrap().ino(), inode);

        // A file in the way is never replaced.
        let other = dir.path().join("other.txt");
        fs::write(&other, b"other").unwrap();
        assert!(taken(move_no_replace_fallback(&to, &other, || {})));
        assert_eq!(fs::read(&to).unwrap(), b"a");
        assert_eq!(fs::read(&other).unwrap(), b"other");

        // A folder claims the new name with an empty folder and is renamed over the claim.
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("inside.txt"), b"inside").unwrap();
        let moved = dir.path().join("moved");
        move_no_replace_fallback(&folder, &moved, || {}).unwrap();
        assert!(fs::symlink_metadata(&folder).is_err());
        assert_eq!(fs::read(moved.join("inside.txt")).unwrap(), b"inside");

        // Neither an empty folder nor a file in the way is replaced, and no claim is left behind.
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(taken(move_no_replace_fallback(&moved, &empty, || {})));
        assert!(taken(move_no_replace_fallback(&moved, &other, || {})));
        assert_eq!(fs::read(moved.join("inside.txt")).unwrap(), b"inside");
        assert!(fs::read_dir(&empty).unwrap().next().is_none());
        assert_eq!(fs::read(&other).unwrap(), b"other");
        assert_eq!(
            list_dir_names(dir.path()),
            vec!["b.txt", "empty", "moved", "other.txt"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_moves_live_and_dangling_links_without_following_them() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"target").unwrap();
        let live = dir.path().join("live");
        std::os::unix::fs::symlink(&target, &live).unwrap();
        let nowhere = dir.path().join("nowhere");
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();

        // A link in the way, even a dangling one, is never replaced.
        assert!(taken(move_no_replace_fallback(&live, &dangling, || {})));
        assert_eq!(fs::read_link(&dangling).unwrap(), nowhere);
        assert_eq!(fs::read_link(&live).unwrap(), target);

        for (from, to, points_to) in [
            (&live, dir.path().join("live-moved"), &target),
            (&dangling, dir.path().join("dangling-moved"), &nowhere),
        ] {
            move_no_replace_fallback(from, &to, || {}).unwrap();
            assert!(fs::symlink_metadata(from).is_err());
            assert!(fs::symlink_metadata(&to).unwrap().file_type().is_symlink());
            assert_eq!(&fs::read_link(&to).unwrap(), points_to);
        }
        assert_eq!(fs::read(&target).unwrap(), b"target");
        assert!(fs::symlink_metadata(&nowhere).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_keeps_a_file_saved_over_the_source_during_the_move() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("notes.txt");
        let to = dir.path().join("moved.txt");
        fs::write(&from, b"before").unwrap();

        // An editor saves by writing a new file and renaming it over the old name, just after the
        // file was linked at the new name and before the old name is let go.
        let result = move_no_replace_fallback(&from, &to, || {
            let saved = dir.path().join(".notes.txt.swp");
            fs::write(&saved, b"after").unwrap();
            fs::rename(&saved, &from).unwrap();
        });
        assert!(
            matches!(result, Err(MoveNoReplaceError::Changed)),
            "{result:?}"
        );
        assert_eq!(fs::read(&from).unwrap(), b"after");
        assert_eq!(fs::read(&to).unwrap(), b"before");
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_says_the_file_stayed_when_its_new_name_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("notes.txt");
        let to = dir.path().join("moved.txt");
        fs::write(&from, b"before").unwrap();

        // Something removes the new name just after the link; the old name must stay, and the
        // error must not claim a copy at the new name.
        let result = move_no_replace_fallback(&from, &to, || fs::remove_file(&to).unwrap());
        match &result {
            Err(MoveNoReplaceError::Io(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::NotFound);
                assert!(err.to_string().contains("stayed where it was"), "{err}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&from).unwrap(), b"before");
        assert!(fs::symlink_metadata(&to).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_is_done_when_the_old_name_is_already_gone() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("notes.txt");
        let to = dir.path().join("moved.txt");
        fs::write(&from, b"before").unwrap();

        let result = move_no_replace_fallback(&from, &to, || fs::remove_file(&from).unwrap());
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read(&to).unwrap(), b"before");
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_clears_only_its_own_claim() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        let to = dir.path().join("claimed");
        let away = dir.path().join("away");

        // The folder goes away after the claim: the rename fails and the claim is cleared.
        fs::create_dir(&folder).unwrap();
        let result = move_no_replace_fallback(&folder, &to, || fs::rename(&folder, &away).unwrap());
        assert!(
            matches!(result, Err(MoveNoReplaceError::Io(_))),
            "{result:?}"
        );
        assert!(fs::symlink_metadata(&to).is_err());

        // Another program also swaps the claim for an empty folder of its own: that one stays.
        fs::rename(&away, &folder).unwrap();
        let result = move_no_replace_fallback(&folder, &to, || {
            fs::rename(&folder, &away).unwrap();
            fs::remove_dir(&to).unwrap();
            fs::create_dir(dir.path().join("theirs")).unwrap();
            fs::rename(dir.path().join("theirs"), &to).unwrap();
        });
        assert!(taken(result));
        assert!(fs::metadata(&to).unwrap().is_dir());
        assert!(fs::metadata(&away).unwrap().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn move_no_replace_fallback_claims_nothing_for_a_folder_it_cannot_rename() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let claimed = Cell::new(false);

        // Into itself.
        let inside = folder.join("sub");
        let result = move_no_replace_fallback(&folder, &inside, || claimed.set(true));
        assert!(
            matches!(&result, Err(MoveNoReplaceError::Io(err)) if err.raw_os_error() == Some(libc::EINVAL)),
            "{result:?}"
        );
        assert!(!claimed.get());
        assert!(fs::symlink_metadata(&inside).is_err());

        // Onto another file system, when this machine has a second one to try.
        let shm = Path::new("/dev/shm");
        if let (Ok(here), Ok(there)) = (fs::metadata(dir.path()), fs::metadata(shm)) {
            use std::os::unix::fs::MetadataExt;
            if here.dev() != there.dev() {
                let elsewhere = tempfile::tempdir_in(shm).unwrap();
                let to = elsewhere.path().join("folder");
                let result = move_no_replace_fallback(&folder, &to, || claimed.set(true));
                assert!(
                    matches!(&result, Err(MoveNoReplaceError::Io(err)) if err.kind() == io::ErrorKind::CrossesDevices),
                    "{result:?}"
                );
                assert!(!claimed.get());
                assert!(fs::symlink_metadata(&to).is_err());
            }
        }
        assert!(fs::metadata(&folder).unwrap().is_dir());
    }
}
