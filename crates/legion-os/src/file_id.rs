//! Stable per-file identity and metadata change timestamp (`ctime` / NTFS `ChangeTime`).
//!
//! Used by policy checks, caches, and TOCTOU checks to tell two distinct files apart without ever
//! performing a blocking open on FIFOs, devices, or sockets.

use std::fs::File;
use std::path::{Path, PathBuf};

/// Stable non-blocking filesystem identity (`(dev, ino)` on Unix, `(volume, file_index)` on
/// Windows) obtained without opening a FIFO, device, or blocking data stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PathIdentity {
    /// Device number (`st_dev`) on Unix, or volume serial number on Windows.
    pub volume: u64,
    /// Inode number (`st_ino`) on Unix, or 64-bit NTFS/ReFS file index on Windows.
    pub index: u64,
}

impl PathIdentity {
    /// Queries the filesystem identity of `path` (following symbolic links) without performing a
    /// blocking open on FIFOs, devices, or sockets.
    pub fn from_path(path: &Path) -> Option<PathIdentity> {
        imp::path_identity(path)
    }
}

/// Stable filesystem identity and metadata change time of an open regular file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId {
    /// Device number (`st_dev`) on Unix, or volume serial number on Windows.
    pub volume: u64,
    /// Inode number (`st_ino`) on Unix, or 64-bit NTFS/ReFS file index on Windows.
    pub index: u64,
    /// Metadata change timestamp: Unix `ctime` in nanoseconds since epoch, or Windows
    /// `FILE_BASIC_INFO::ChangeTime` in 100-nanosecond ticks since 1601, when available.
    pub change_time: Option<i128>,
}

/// Reads the identity and change time from an already-open [`File`] handle.
pub fn from_file(file: &File) -> Option<FileId> {
    imp::from_file(file)
}

/// Reads the identity and change time for `path` (following symbolic links) without blocking on
/// FIFOs, devices, or sockets.
pub fn from_path(path: &Path) -> Option<FileId> {
    imp::from_path(path)
}

/// Queries the non-blocking [`PathIdentity`] of `path` (following symbolic links).
pub fn path_identity(path: &Path) -> Option<PathIdentity> {
    imp::path_identity(path)
}

/// Queries the non-blocking [`PathIdentity`] of `path` without following a final symbolic link.
pub fn path_identity_nofollow(path: &Path) -> Option<PathIdentity> {
    imp::path_identity_nofollow(path)
}

/// Queries the OS file birth / creation time of `path` (following symbolic links):
/// - Linux: `statx` `STATX_BTIME` in nanoseconds since the Unix epoch.
/// - macOS: `stat` `st_birthtimespec` in nanoseconds since the Unix epoch.
/// - Windows: `FILE_BASIC_INFO::CreationTime` in 100-nanosecond ticks since 1601.
///
/// Returns `None` when the filesystem does not provide a birth time or `path` cannot be queried.
pub fn birth_time(path: &Path) -> Option<i128> {
    imp::birth_time(path, true)
}

/// Like [`birth_time`], without following a final symbolic link.
pub fn birth_time_nofollow(path: &Path) -> Option<i128> {
    imp::birth_time(path, false)
}

/// Attempts an OS-native fast path lookup of a file or directory by its filesystem `index`
/// (inode / NTFS file reference number), using `volume_hint` and `ancestor_hint` (the old path or
/// its nearest existing ancestor) to locate the volume:
/// - macOS: opens `/.vol/<dev>/<ino>` and resolves the current path via `fcntl(F_GETPATH)`, trying
///   `volume_hint` first and then the device id of the nearest existing ancestor.
/// - Windows: opens the nearest existing ancestor on an NTFS volume (skipping ReFS and FAT/exFAT)
///   and calls `OpenFileById` + `GetFinalPathNameByHandleW`.
/// - Linux and other OSes: returns `None` (callers fall back to bounded directory search).
pub fn resolve_by_id(
    volume_hint: Option<u64>,
    index: u64,
    ancestor_hint: &Path,
) -> Option<PathBuf> {
    imp::resolve_by_id(volume_hint, index, ancestor_hint)
}

/// Strips a Windows verbatim prefix (`\\?\` or `\\?\UNC\`) from a path returned by
/// `GetFinalPathNameByHandleW`, preserving normal drive (`C:\...`) and UNC (`\\server\share\...`)
/// forms.
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

#[cfg(any(target_os = "macos", windows))]
fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path;
    loop {
        if std::fs::metadata(cur).is_ok() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::{self, File, Metadata};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::{FileId, PathIdentity};

    fn from_meta(meta: &Metadata) -> FileId {
        let change_time = i128::from(meta.ctime())
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(meta.ctime_nsec()));
        FileId {
            volume: meta.dev(),
            index: meta.ino(),
            change_time: Some(change_time),
        }
    }

    pub(super) fn from_file(file: &File) -> Option<FileId> {
        file.metadata().ok().map(|meta| from_meta(&meta))
    }

    pub(super) fn from_path(path: &Path) -> Option<FileId> {
        // `stat(2)` inspects metadata without opening the file, so it never blocks on FIFOs or
        // triggers device opens.
        fs::metadata(path).ok().map(|meta| from_meta(&meta))
    }

    pub(super) fn path_identity(path: &Path) -> Option<PathIdentity> {
        fs::metadata(path).ok().map(|meta| PathIdentity {
            volume: meta.dev(),
            index: meta.ino(),
        })
    }

    pub(super) fn path_identity_nofollow(path: &Path) -> Option<PathIdentity> {
        fs::symlink_metadata(path).ok().map(|meta| PathIdentity {
            volume: meta.dev(),
            index: meta.ino(),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn birth_time(path: &Path, follow_symlinks: bool) -> Option<i128> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let flags = if follow_symlinks {
            0
        } else {
            libc::AT_SYMLINK_NOFOLLOW
        };
        #[allow(unsafe_code)]
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::statx(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                flags,
                libc::STATX_BTIME,
                &mut stx,
            )
        };
        if rc != 0 || (stx.stx_mask & libc::STATX_BTIME) == 0 {
            return None;
        }
        if stx.stx_btime.tv_sec == 0 && stx.stx_btime.tv_nsec == 0 {
            return None;
        }
        Some(
            i128::from(stx.stx_btime.tv_sec)
                .saturating_mul(1_000_000_000)
                .saturating_add(i128::from(stx.stx_btime.tv_nsec)),
        )
    }

    #[cfg(target_os = "macos")]
    pub(super) fn birth_time(path: &Path, follow_symlinks: bool) -> Option<i128> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        #[allow(unsafe_code)]
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        #[allow(unsafe_code)]
        let rc = unsafe {
            if follow_symlinks {
                libc::stat(c_path.as_ptr(), &mut st)
            } else {
                libc::lstat(c_path.as_ptr(), &mut st)
            }
        };
        if rc != 0 {
            return None;
        }
        let sec = st.st_birthtimespec.tv_sec;
        let nsec = st.st_birthtimespec.tv_nsec;
        if sec <= 0 && nsec == 0 {
            return None;
        }
        Some(
            i128::from(sec)
                .saturating_mul(1_000_000_000)
                .saturating_add(i128::from(nsec)),
        )
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn birth_time(path: &Path, follow_symlinks: bool) -> Option<i128> {
        let meta = if follow_symlinks {
            fs::metadata(path).ok()?
        } else {
            fs::symlink_metadata(path).ok()?
        };
        let created = meta.created().ok()?;
        let dur = created.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(i128::try_from(dur.as_nanos()).ok()?)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn resolve_by_id(
        volume_hint: Option<u64>,
        index: u64,
        ancestor_hint: &Path,
    ) -> Option<std::path::PathBuf> {
        use std::ffi::{CStr, CString, OsStr};
        use std::os::unix::ffi::OsStrExt;

        let mut candidates: Vec<u64> = Vec::with_capacity(2);
        if let Some(dev) = volume_hint {
            candidates.push(dev);
        }
        if let Some(anc) = super::nearest_existing_ancestor(ancestor_hint)
            && let Ok(meta) = fs::metadata(&anc)
        {
            let anc_dev = meta.dev();
            if !candidates.contains(&anc_dev) {
                candidates.push(anc_dev);
            }
        }
        for dev in candidates {
            let vol_path = format!("/.vol/{dev}/{index}");
            let Ok(c_vol) = CString::new(vol_path.as_bytes()) else {
                continue;
            };
            #[allow(unsafe_code)]
            let fd = unsafe {
                libc::open(
                    c_vol.as_ptr(),
                    libc::O_RDONLY | libc::O_EVTONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                continue;
            }
            let mut buf = [0 as libc::c_char; libc::PATH_MAX as usize];
            #[allow(unsafe_code)]
            let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
            #[allow(unsafe_code)]
            unsafe {
                libc::close(fd);
            }
            if rc != -1 {
                #[allow(unsafe_code)]
                let bytes = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes();
                if !bytes.is_empty() {
                    return Some(std::path::PathBuf::from(OsStr::from_bytes(bytes)));
                }
            }
        }
        None
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn resolve_by_id(
        _volume_hint: Option<u64>,
        _index: u64,
        _ancestor_hint: &Path,
    ) -> Option<std::path::PathBuf> {
        None
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::File;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
        FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo,
        FileIdType, GetFileInformationByHandle, GetFileInformationByHandleEx,
        GetFinalPathNameByHandleW, OPEN_EXISTING, OpenFileById,
    };
    use windows::core::PCWSTR;

    use super::{FileId, PathIdentity};

    struct MetadataHandle(HANDLE);

    impl Drop for MetadataHandle {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned Win32 handle obtained from `CreateFileW`.
                #[allow(unsafe_code)]
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// Opens a metadata-only handle (`dwDesiredAccess = 0`) with `FILE_FLAG_BACKUP_SEMANTICS` so
    /// directories and files can be queried without opening a data stream or triggering sharing
    /// conflicts.
    fn open_metadata_handle_opts(path: &Path, follow_symlinks: bool) -> Option<MetadataHandle> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let flags = if follow_symlinks {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        };
        // SAFETY: `wide` is NUL-terminated for the duration of the call; `dwDesiredAccess = 0`
        // requests metadata query only without reading or writing the underlying object.
        #[allow(unsafe_code)]
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
        }
        .ok()?;
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return None;
        }
        Some(MetadataHandle(handle))
    }

    fn open_metadata_handle(path: &Path) -> Option<MetadataHandle> {
        open_metadata_handle_opts(path, true)
    }

    fn from_raw_handle(handle: HANDLE) -> Option<FileId> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `handle` is valid for the duration of the call and `info` is properly aligned.
        #[allow(unsafe_code)]
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) }.is_ok();
        if !ok {
            return None;
        }
        let volume = u64::from(info.dwVolumeSerialNumber);
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);

        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: `handle` is valid and `basic` is properly aligned with matching byte length.
        #[allow(unsafe_code)]
        let change_time = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                u32::try_from(size_of::<FILE_BASIC_INFO>()).unwrap_or(0),
            )
        }
        .ok()
        .map(|()| i128::from(basic.ChangeTime));

        Some(FileId {
            volume,
            index,
            change_time,
        })
    }

    pub(super) fn from_file(file: &File) -> Option<FileId> {
        from_raw_handle(HANDLE(file.as_raw_handle()))
    }

    pub(super) fn from_path(path: &Path) -> Option<FileId> {
        let handle = open_metadata_handle(path)?;
        from_raw_handle(handle.0)
    }

    pub(super) fn path_identity(path: &Path) -> Option<PathIdentity> {
        path_identity_opts(path, true)
    }

    pub(super) fn path_identity_nofollow(path: &Path) -> Option<PathIdentity> {
        path_identity_opts(path, false)
    }

    fn path_identity_opts(path: &Path, follow_symlinks: bool) -> Option<PathIdentity> {
        let handle = open_metadata_handle_opts(path, follow_symlinks)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `handle.0` is valid for the duration of the call and `info` is properly aligned.
        #[allow(unsafe_code)]
        let ok = unsafe { GetFileInformationByHandle(handle.0, &mut info) }.is_ok();
        if !ok {
            return None;
        }
        let volume = u64::from(info.dwVolumeSerialNumber);
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Some(PathIdentity { volume, index })
    }

    pub(super) fn birth_time(path: &Path, follow_symlinks: bool) -> Option<i128> {
        let handle = open_metadata_handle_opts(path, follow_symlinks)?;
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: `handle.0` is valid and `basic` is properly aligned with matching byte length.
        #[allow(unsafe_code)]
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileBasicInfo,
                (&raw mut basic).cast(),
                u32::try_from(size_of::<FILE_BASIC_INFO>()).unwrap_or(0),
            )
        }
        .is_ok();
        if !ok || basic.CreationTime <= 0 {
            return None;
        }
        Some(i128::from(basic.CreationTime))
    }

    pub(super) fn resolve_by_id(
        _volume_hint: Option<u64>,
        index: u64,
        ancestor_hint: &Path,
    ) -> Option<std::path::PathBuf> {
        let ancestor = super::nearest_existing_ancestor(ancestor_hint)?;
        // Per design D11.1, Windows OpenFileById fast lookup is restricted to NTFS (skip ReFS).
        let fs_name = crate::fs_kind::windows_volume_fs_name(&ancestor)?;
        if !fs_name.eq_ignore_ascii_case("NTFS") {
            return None;
        }
        let vol_handle = open_metadata_handle(&ancestor)?;
        let desc = FILE_ID_DESCRIPTOR {
            dwSize: u32::try_from(size_of::<FILE_ID_DESCRIPTOR>()).ok()?,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: index as i64,
            },
        };
        // SAFETY: `vol_handle.0` is a valid handle on the NTFS volume and `desc` has valid size.
        #[allow(unsafe_code)]
        let raw_target = unsafe {
            OpenFileById(
                vol_handle.0,
                &desc,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                FILE_FLAG_BACKUP_SEMANTICS,
            )
        }
        .ok()?;
        if raw_target == INVALID_HANDLE_VALUE || raw_target.is_invalid() {
            return None;
        }
        let target = MetadataHandle(raw_target);
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `target.0` is a valid handle and `buf` is a writable UTF-16 buffer.
            #[allow(unsafe_code)]
            let len =
                unsafe { GetFinalPathNameByHandleW(target.0, &mut buf, FILE_NAME_NORMALIZED) };
            if len == 0 {
                return None;
            }
            let len_usize = usize::try_from(len).ok()?;
            if len_usize < buf.len() {
                let raw = String::from_utf16_lossy(&buf[..len_usize]);
                return Some(std::path::PathBuf::from(
                    super::strip_windows_verbatim_prefix(&raw),
                ));
            }
            if len_usize > 65_536 {
                return None;
            }
            buf.resize(len_usize + 1, 0);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::fs::File;
    use std::path::Path;

    use super::{FileId, PathIdentity};

    pub(super) fn from_file(_file: &File) -> Option<FileId> {
        None
    }

    pub(super) fn from_path(_path: &Path) -> Option<FileId> {
        None
    }

    pub(super) fn path_identity(_path: &Path) -> Option<PathIdentity> {
        None
    }

    pub(super) fn path_identity_nofollow(_path: &Path) -> Option<PathIdentity> {
        None
    }

    pub(super) fn birth_time(_path: &Path, _follow_symlinks: bool) -> Option<i128> {
        None
    }

    pub(super) fn resolve_by_id(
        _volume_hint: Option<u64>,
        _index: u64,
        _ancestor_hint: &Path,
    ) -> Option<std::path::PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_matches_same_file_and_changes_on_rename_replacement() {
        let dir = tempfile::tempdir().ok();
        let Some(dir) = dir else {
            return;
        };
        let target = dir.path().join("photo.png");
        let replacement = dir.path().join("replacement.png");
        assert!(std::fs::write(&target, b"12345678").is_ok());
        assert!(std::fs::write(&replacement, b"87654321").is_ok());

        let f1 = File::open(&target).ok();
        let id1 = f1.as_ref().and_then(from_file);
        let id1_path = from_path(&target);
        assert!(id1.is_some());
        assert_eq!(id1, id1_path);
        assert_eq!(
            path_identity(&target),
            id1.map(|id| PathIdentity {
                volume: id.volume,
                index: id.index,
            })
        );
        drop(f1);

        assert!(std::fs::rename(&replacement, &target).is_ok());
        let id2 = from_path(&target);
        assert!(id2.is_some());
        assert_ne!(
            id1.map(|i| (i.volume, i.index)),
            id2.map(|i| (i.volume, i.index))
        );
    }

    #[test]
    fn verbatim_prefix_stripping_preserves_drive_and_unc() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\me\notes\plan.md"),
            r"C:\Users\me\notes\plan.md"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\nas\share\plan.md"),
            r"\\nas\share\plan.md"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"C:\Users\me\plan.md"),
            r"C:\Users\me\plan.md"
        );
    }

    #[test]
    fn birth_time_and_resolve_by_id_exercise_current_os() {
        // Use a real disk directory under the worktree's target dir (not /tmp tmpfs, which may
        // not report STATX_BTIME on older kernels).
        let base = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let dir = tempfile::tempdir_in(&base).or_else(|_| tempfile::tempdir());
        let Ok(dir) = dir else {
            return;
        };
        let orig = dir.path().join("plan.md");
        assert!(std::fs::write(&orig, b"hello").is_ok());

        let id = path_identity(&orig);
        assert!(id.is_some());
        let bt = birth_time(&orig);
        assert_eq!(bt, birth_time_nofollow(&orig));

        let moved = dir.path().join("roadmap.md");
        assert!(std::fs::rename(&orig, &moved).is_ok());
        assert_eq!(path_identity(&moved), id);
        assert_eq!(birth_time(&moved), bt);

        // On macOS and Windows (NTFS), `resolve_by_id` resolves the moved path directly.
        #[cfg(any(target_os = "macos", windows))]
        if let Some(pid) = id {
            let resolved = resolve_by_id(Some(pid.volume), pid.index, dir.path());
            if let Some(found) = resolved {
                assert_eq!(path_identity(&found), Some(pid));
            }
        }
    }
}
