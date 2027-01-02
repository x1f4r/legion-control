//! Files that nobody but this account may read.
//!
//! On Unix that is the mode of the file and who owns it, and on macOS also a list of rights beside
//! the mode, which a file may get from its folder and the mode does not show. On Windows it is a list
//! of rights of its own, which the folder above does not change: full control for this account, the
//! administrators and the system, and nothing for anybody else.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::Result;
use crate::atomic::{WriteOptions, write_atomic_secret};

/// Writes `bytes` to `path` as [`write_atomic`](crate::atomic::write_atomic) does, for this account
/// alone, whatever rights an older file had or the folder hands on. No other account can open the
/// file once there is something in it, also not under its temporary name.
///
/// One gap is left, on macOS and in a folder that hands on rights: whoever opens the file in the
/// instant in which it is still empty can go on reading it. In a folder that
/// [`make_private`] has closed there is none.
pub fn write_private(path: &Path, bytes: &[u8], options: WriteOptions) -> Result<()> {
    write_private_from(path, &mut io::Cursor::new(bytes), options)
}

fn write_private_from<R: Read>(path: &Path, reader: &mut R, options: WriteOptions) -> Result<()> {
    let options = options.mode(0o600).force_mode(true);
    write_atomic_secret(path, reader, options, platform::take_from_others)?;
    Ok(())
}

/// Takes every right to a file or a folder from other accounts. What is made in such a folder from
/// then on is out of their reach too.
pub fn make_private(path: &Path) -> Result<()> {
    platform::make_private(path)
}

/// Who besides this account may read or change this open file or folder, in words that end a sentence
/// such as "others can read it: ". `None` if nobody can; an administrator always can. The folders above
/// it do not count.
pub fn open_to_others(file: &File) -> io::Result<Option<String>> {
    platform::open_to_others(file)
}

#[cfg(unix)]
mod platform {
    use std::fs::{File, Permissions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    use crate::user::effective_uid;
    use crate::{OsError, Result};

    pub(super) fn make_private(path: &Path) -> Result<()> {
        let failed = |error| {
            OsError::from_io(
                format!("cannot take {} from other accounts", path.display()),
                error,
            )
        };
        let folder = std::fs::metadata(path).map_err(failed)?.is_dir();
        let mode = if folder { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, Permissions::from_mode(mode)).map_err(failed)?;
        #[cfg(target_os = "macos")]
        File::open(path)
            .and_then(|file| super::access_list::clear(&file))
            .map_err(failed)?;
        Ok(())
    }

    /// The same for a file that was just made with the mode 0600.
    pub(super) fn take_from_others(file: &File) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        super::access_list::clear(file)?;
        #[cfg(not(target_os = "macos"))]
        let _ = file;
        Ok(())
    }

    pub(super) fn open_to_others(file: &File) -> io::Result<Option<String>> {
        let meta = file.metadata()?;
        if effective_uid().is_some_and(|uid| uid != meta.uid()) {
            return Ok(Some(format!(
                "it belongs to the account with the number {}",
                meta.uid()
            )));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Ok(Some(format!("its mode is {mode:03o}")));
        }
        #[cfg(target_os = "macos")]
        if super::access_list::allows_anything(file)? {
            return Ok(Some(
                "an access control list gives somebody a right to it".to_owned(),
            ));
        }
        Ok(None)
    }
}

/// The access control list that a file on macOS may have beside its mode. Its entries allow or deny
/// something to an account or a group, and a folder can hand them on to everything made in it. On
/// Linux the mode limits such a list, so there is nothing to look at.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod access_list {
    use std::ffi::{c_int, c_uint, c_void};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::ptr::null_mut;

    /// `ACL_TYPE_EXTENDED` of `<sys/acl.h>`, the only kind there is.
    const EXTENDED: c_uint = 0x100;
    /// `ACL_FIRST_ENTRY` and `ACL_NEXT_ENTRY`.
    const FIRST: c_int = 0;
    const NEXT: c_int = -1;
    /// `ACL_EXTENDED_DENY`. An entry of any other kind counts as one that allows.
    const DENY: c_uint = 2;

    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_free(list: *mut c_void) -> c_int;
        fn acl_get_fd_np(fd: c_int, kind: c_uint) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, list: *mut c_void, kind: c_uint) -> c_int;
        fn acl_get_entry(list: *mut c_void, which: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_uint) -> c_int;
    }

    /// A list that is freed once.
    struct List(*mut c_void);

    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: each `List` holds what one call has allocated.
            unsafe { acl_free(self.0) };
        }
    }

    /// The list of an open file, `None` if it has none.
    fn of(file: &File) -> io::Result<Option<List>> {
        // SAFETY: the descriptor is open as long as `file` is.
        let list = unsafe { acl_get_fd_np(file.as_raw_fd(), EXTENDED) };
        if !list.is_null() {
            return Ok(Some(List(list)));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            _ => Err(error),
        }
    }

    /// Whether an entry allows something, to whomever: one for this account alone is of no use, as it
    /// owns the file.
    pub(super) fn allows_anything(file: &File) -> io::Result<bool> {
        let Some(list) = of(file)? else {
            return Ok(false);
        };
        let mut which = FIRST;
        loop {
            let mut entry = null_mut();
            // SAFETY: `list` is a whole list. The entry points into it and is used before it is freed.
            if unsafe { acl_get_entry(list.0, which, &mut entry) } != 0 {
                return Ok(false);
            }
            which = NEXT;
            let mut tag = 0;
            // SAFETY: `entry` is the one that the call above has given.
            if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if tag != DENY {
                return Ok(true);
            }
        }
    }

    /// Takes every entry out. Where there is no list, as on a disk that knows none, nothing is
    /// changed.
    pub(super) fn clear(file: &File) -> io::Result<()> {
        if of(file)?.is_none() {
            return Ok(());
        }
        // SAFETY: an empty list is allocated and freed by `List`.
        let empty = unsafe { acl_init(0) };
        if empty.is_null() {
            return Err(io::Error::last_os_error());
        }
        let empty = List(empty);
        // SAFETY: the descriptor is open as long as `file` is, and the list is whole.
        match unsafe { acl_set_fd_np(file.as_raw_fd(), empty.0, EXTENDED) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr::null_mut;

    use windows::Win32::Foundation::{
        GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WIN32_ERROR,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW, SetSecurityInfo,
    };
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
        GetSecurityDescriptorDacl, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    };
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_READ_DATA, FILE_WRITE_DATA, WRITE_DAC, WRITE_OWNER,
    };
    use windows::Win32::System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE,
        ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE, ACCESS_ALLOWED_OBJECT_ACE_TYPE,
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    use crate::user::current_windows_sid;
    use crate::{OsError, Result};

    /// The system, the administrators, and whoever owns the file, who is looked at by himself.
    const TRUSTED: [&str; 3] = ["S-1-5-18", "S-1-5-32-544", "S-1-3-4"];

    /// Memory that a call of the system has given us to free.
    struct Freed(*mut c_void);

    impl Drop for Freed {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: each `Freed` holds what one call allocated with `LocalAlloc`, once.
                let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
            }
        }
    }

    fn own_sid() -> io::Result<String> {
        current_windows_sid().ok_or_else(|| io::Error::other("this account has no SID"))
    }

    pub(super) fn make_private(path: &Path) -> Result<()> {
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let set = |acl: *const ACL| {
            // SAFETY: `name` ends with a zero, and `with_private_list` gives a whole list.
            #[allow(unsafe_code)]
            unsafe {
                SetNamedSecurityInfoW(
                    PCWSTR::from_raw(name.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(acl),
                    None,
                )
            }
        };
        std::fs::metadata(path)
            .and_then(|meta| with_private_list(meta.is_dir(), set))
            .map_err(|error| {
                OsError::from_io(
                    format!("cannot take {} from other accounts", path.display()),
                    error,
                )
            })
    }

    /// The same for an open file, whose handle has the right `WRITE_DAC`.
    pub(super) fn take_from_others(file: &File) -> io::Result<()> {
        with_private_list(false, |acl| {
            // SAFETY: the handle is open as long as `file` is, and `with_private_list` gives a whole
            // list.
            #[allow(unsafe_code)]
            unsafe {
                SetSecurityInfo(
                    HANDLE(file.as_raw_handle()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(acl),
                    None,
                )
            }
        })
    }

    /// Makes the list of rights that a private file or folder has, and hands it to `set`.
    #[allow(unsafe_code)]
    fn with_private_list(
        folder: bool,
        set: impl FnOnce(*const ACL) -> WIN32_ERROR,
    ) -> io::Result<()> {
        let own = own_sid()?;
        // What is made in a private folder later is private too.
        let inherit = if folder { "OICI" } else { "" };
        let rights =
            format!("D:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)(A;{inherit};FA;;;{own})\0");
        let rights: Vec<u16> = rights.encode_utf16().collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `rights` ends with a zero, and `descriptor` is freed by `_freed`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR::from_raw(rights.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }?;
        let _freed = Freed(descriptor.0);

        let (mut present, mut defaulted) = (BOOL::default(), BOOL::default());
        let mut acl: *mut ACL = null_mut();
        // SAFETY: `descriptor` was made above and lives until the end of this function, and `acl`
        // points into it.
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }?;
        // A missing list would mean full control for everybody.
        if !present.as_bool() || acl.is_null() {
            return Err(io::Error::other("the list of rights is empty"));
        }
        set(acl).ok()?;
        Ok(())
    }

    #[allow(unsafe_code)]
    pub(super) fn open_to_others(file: &File) -> io::Result<Option<String>> {
        let own = own_sid()?;
        let trusted = |sid: &str| sid == own || TRUSTED.contains(&sid);

        let mut owner = PSID::default();
        let mut acl: *mut ACL = null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the handle is open as long as `file` is, and `descriptor`, into which `owner` and
        // `acl` point, is freed by `_freed`.
        unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut acl),
                None,
                Some(&mut descriptor),
            )
        }
        .ok()?;
        let _freed = Freed(descriptor.0);

        let owner = text_of(owner)?;
        if !trusted(&owner) {
            return Ok(Some(format!("it belongs to the account {owner}")));
        }
        if acl.is_null() {
            return Ok(Some("it has no list of rights".to_owned()));
        }
        // SAFETY: `acl` is a whole list inside `descriptor`.
        let count = unsafe { (*acl).AceCount };
        for index in 0..u32::from(count) {
            let mut entry: *mut c_void = null_mut();
            // SAFETY: `index` is below the number of entries of this list.
            unsafe { GetAce(acl, index, &mut entry) }?;
            // SAFETY: every entry begins with this header.
            let header = unsafe { entry.cast::<ACE_HEADER>().read_unaligned() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
                continue;
            }
            let who = match u32::from(header.AceType) {
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                    let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
                    // SAFETY: both types of entry have this shape, as far as it goes.
                    let mask = unsafe { std::ptr::addr_of!((*entry).Mask).read_unaligned() };
                    let harmful = FILE_READ_DATA.0
                        | FILE_WRITE_DATA.0
                        | FILE_APPEND_DATA.0
                        | DELETE.0
                        | WRITE_DAC.0
                        | WRITE_OWNER.0
                        | GENERIC_READ.0
                        | GENERIC_WRITE.0
                        | GENERIC_ALL.0;
                    if mask & harmful == 0 {
                        continue;
                    }
                    // SAFETY: the SID begins here and ends inside the entry.
                    let sid = unsafe { std::ptr::addr_of_mut!((*entry).SidStart) };
                    text_of(PSID(sid.cast()))?
                }
                // No file has these, and who is meant stands elsewhere in them.
                ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                    "an object".to_owned()
                }
                _ => continue,
            };
            if !trusted(&who) {
                return Ok(Some(format!("{who} has a right to it")));
            }
        }
        Ok(None)
    }

    #[allow(unsafe_code)]
    fn text_of(sid: PSID) -> io::Result<String> {
        if sid.0.is_null() {
            return Err(io::Error::other("the system names nobody"));
        }
        let mut text = PWSTR::null();
        // SAFETY: `sid` is a whole SID, and `text` is freed by `_freed`.
        unsafe { ConvertSidToStringSidW(sid, &mut text) }?;
        let _freed = Freed(text.0.cast());
        // SAFETY: the text that the call gave ends with a zero.
        Ok(String::from_utf16_lossy(unsafe { text.as_wide() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn others(path: &Path) -> Option<String> {
        open_to_others(&File::open(path).unwrap()).unwrap()
    }

    #[test]
    fn a_private_file_is_so_from_the_start_and_also_over_an_open_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        write_private(&path, b"one", WriteOptions::default().no_replace(true)).unwrap();
        assert_eq!(others(&path), None);
        assert!(write_private(&path, b"two", WriteOptions::default().no_replace(true)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"one");

        open_it(&path);
        assert!(others(&path).is_some());
        write_private(&path, b"two", WriteOptions::default()).unwrap();
        assert_eq!(
            (others(&path), std::fs::read(&path).unwrap()),
            (None, b"two".to_vec())
        );
    }

    /// Gives its bytes one by one, and looks before each whether others could read the file they go to.
    struct Watched<'a> {
        folder: &'a Path,
        bytes: &'a [u8],
        seen: usize,
        fails: bool,
    }

    impl Read for Watched<'_> {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            let mut entries = std::fs::read_dir(self.folder).unwrap();
            let file = entries.next().unwrap().unwrap().path();
            assert!(entries.next().is_none());
            assert!(file.to_string_lossy().contains("legion-tmp"));
            // On Windows nobody can open it, and on Unix nobody but this account.
            #[cfg(windows)]
            assert_eq!(File::open(&file).unwrap_err().raw_os_error(), Some(32));
            #[cfg(unix)]
            assert_eq!(others(&file), None);
            self.seen += 1;
            let Some((first, rest)) = self.bytes.split_first() else {
                return match self.fails {
                    true => Err(io::Error::other("nothing more to read")),
                    false => Ok(0),
                };
            };
            into[0] = *first;
            self.bytes = rest;
            Ok(1)
        }
    }

    #[test]
    fn nobody_can_open_a_private_file_while_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        hand_on(dir.path());
        // Any other file that is made here can be read by everybody.
        #[cfg(any(windows, target_os = "macos"))]
        {
            let plain = dir.path().join("plain");
            std::fs::write(&plain, "").unwrap();
            assert!(others(&plain).is_some());
            std::fs::remove_file(&plain).unwrap();
        }

        let path = dir.path().join("key");
        for fails in [true, false] {
            let mut reader = Watched {
                folder: dir.path(),
                bytes: b"one",
                seen: 0,
                fails,
            };
            let written = write_private_from(&path, &mut reader, WriteOptions::create_new());
            assert_eq!((written.is_err(), reader.seen), (fails, 4), "{written:?}");
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, usize::from(!fails), "{written:?}");
        }
        assert_eq!(others(&path), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
    }

    #[test]
    fn a_private_folder_can_still_be_used_and_hands_nothing_on() {
        let dir = tempfile::tempdir().unwrap();
        hand_on(dir.path());
        make_private(dir.path()).unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        // Its mode is that of any new file on Unix, where the folder is closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(others(dir.path()), None);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(others(&path), None);
        make_private(&path).unwrap();
        assert_eq!(others(&path), None);
    }

    /// Only an entry that allows something opens a file, and a mode cannot take it away.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_access_control_list_opens_a_file_that_its_mode_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        write_private(&path, b"one", WriteOptions::default()).unwrap();
        run("/bin/chmod", &["+a", "everyone deny delete"], &path);
        assert_eq!(others(&path), None);
        run("/bin/chmod", &["+a", "everyone allow read"], &path);
        run("/bin/chmod", &["600"], &path);
        assert!(others(&path).unwrap().contains("access control list"));
        make_private(&path).unwrap();
        assert_eq!(others(&path), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn run(program: &str, args: &[&str], path: &Path) {
        let mut command = std::process::Command::new(program);
        // `icacls` wants the path first, and `chmod` last.
        match cfg!(windows) {
            true => command.arg(path).args(args),
            false => command.args(args).arg(path),
        };
        let done = command.output().unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    /// Lets every account into a folder and into all that is made in it, where a system knows that.
    fn hand_on(folder: &Path) {
        #[cfg(windows)]
        run("icacls", &["/grant", "*S-1-1-0:(OI)(CI)(M)"], folder);
        #[cfg(target_os = "macos")]
        run(
            "/bin/chmod",
            &[
                "+a",
                "everyone allow read,execute,list,search,file_inherit,directory_inherit",
            ],
            folder,
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(unix)]
    fn open_it(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(others(path).unwrap(), "its mode is 640");
    }

    /// Gives every account the right to read it.
    #[cfg(windows)]
    fn open_it(path: &Path) {
        run("icacls", &["/grant", "*S-1-1-0:(R)"], path);
        assert_eq!(others(path).unwrap(), "S-1-1-0 has a right to it");
    }
}
