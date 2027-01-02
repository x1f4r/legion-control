//! Files that nobody but this account may read.
//!
//! On Unix that is the mode of the file and who owns it. On Windows it is a list of rights of its
//! own, which the folder above does not change: full control for this account, the administrators and
//! the system, and nothing for anybody else.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::Result;
use crate::atomic::{WriteOptions, write_atomic_prepared};

/// Writes `bytes` to `path` as [`write_atomic`](crate::atomic::write_atomic) does, and makes the file
/// private before it can be seen under its name, whatever rights an older one had.
pub fn write_private(path: &Path, bytes: &[u8], options: WriteOptions) -> Result<()> {
    write_atomic_prepared(
        path,
        bytes,
        options.mode(0o600).force_mode(true),
        make_private,
    )
}

/// Takes every right to a file or a folder from other accounts.
pub fn make_private(path: &Path) -> Result<()> {
    platform::make_private(path)
}

/// Who besides this account may read or change this open file, in words that end a sentence such as
/// "others can read it: ". `None` if nobody can; an administrator always can.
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
        std::fs::set_permissions(path, Permissions::from_mode(mode)).map_err(failed)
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
        Ok((mode & 0o077 != 0).then(|| format!("its mode is {mode:03o}")))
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
        GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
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

    #[allow(unsafe_code)]
    pub(super) fn make_private(path: &Path) -> Result<()> {
        let failed = |error: io::Error| {
            OsError::from_io(
                format!("cannot take {} from other accounts", path.display()),
                error,
            )
        };
        let own = own_sid().map_err(failed)?;
        // What is made in a private folder later is private too.
        let folder = std::fs::metadata(path).map_err(failed)?.is_dir();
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
        }
        .map_err(|error| failed(error.into()))?;
        let _freed = Freed(descriptor.0);

        let (mut present, mut defaulted) = (BOOL::default(), BOOL::default());
        let mut acl: *mut ACL = null_mut();
        // SAFETY: `descriptor` was made above and lives until the end of this function, and `acl`
        // points into it.
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }
            .map_err(|error| failed(error.into()))?;
        // A missing list would mean full control for everybody.
        if !present.as_bool() || acl.is_null() {
            return Err(failed(io::Error::other("the list of rights is empty")));
        }

        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `name` ends with a zero and `acl` is a whole list inside `descriptor`.
        let code = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR::from_raw(name.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(acl),
                None,
            )
        };
        code.ok().map_err(|error| failed(error.into()))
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

    #[test]
    fn a_private_folder_can_still_be_used() {
        let dir = tempfile::tempdir().unwrap();
        make_private(dir.path()).unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        make_private(&path).unwrap();
        assert_eq!(others(&path), None);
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
        let done = std::process::Command::new("icacls")
            .arg(path)
            .args(["/grant", "*S-1-1-0:(R)"])
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        assert_eq!(others(path).unwrap(), "S-1-1-0 has a right to it");
    }
}
