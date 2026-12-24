//! Opens a file in its default app through the Windows shell and reports what the shell said.
//!
//! `ShellExecuteExW` is called with `SEE_MASK_FLAG_NO_UI`, so Windows shows no error dialog of
//! its own and the caller gets the real reason back. When no app is associated with the file
//! type, the call is repeated with the `openas` verb so Windows shows its own "How do you want to
//! open this file?" picker. That call must show UI, so it leaves `SEE_MASK_FLAG_NO_UI` out, and
//! `openas` is a context-menu verb, so it sets `SEE_MASK_INVOKEIDLIST`. The FFI lives here
//! because `legion-app` forbids unsafe code.

/// Why the Windows shell did not open a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellOpenError {
    /// No app is associated with the file type, and the "Open with" picker could not be shown.
    NoAssociation,
    /// The file, a folder above it, or its drive is not there (a removable drive that was pulled
    /// reports this too).
    NotFound,
    /// The user may not open the file.
    AccessDenied,
    /// The user dismissed a prompt the shell showed, such as the "Open with" picker.
    Cancelled,
    /// Any other Win32 error, carrying its code for technical details.
    Other(u32),
}

/// `ERROR_FILE_NOT_FOUND`.
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_PATH_NOT_FOUND`.
const ERROR_PATH_NOT_FOUND: u32 = 3;
/// `ERROR_ACCESS_DENIED`.
const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_INVALID_DRIVE`.
const ERROR_INVALID_DRIVE: u32 = 15;
/// `ERROR_NOT_READY` (a removable drive with no medium).
const ERROR_NOT_READY: u32 = 21;
/// `ERROR_BAD_NETPATH` (a network share that is gone).
const ERROR_BAD_NETPATH: u32 = 53;
/// `ERROR_DEV_NOT_EXIST` (a device that was removed).
const ERROR_DEV_NOT_EXIST: u32 = 55;
/// `ERROR_INVALID_NAME` (a path the shell cannot take, such as one with an embedded NUL).
#[cfg(windows)]
const ERROR_INVALID_NAME: u32 = 123;
/// `ERROR_NO_ASSOCIATION`.
const ERROR_NO_ASSOCIATION: u32 = 1155;
/// `ERROR_CANCELLED`.
const ERROR_CANCELLED: u32 = 1223;

/// `SEE_MASK_INVOKEIDLIST`: run the verb through the item's shell context menu.
#[cfg(any(windows, test))]
const SEE_MASK_INVOKEIDLIST: u32 = 0x0000_000C;
/// `SEE_MASK_NOASYNC`: finish before returning, since the calling thread ends right after.
#[cfg(any(windows, test))]
const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
/// `SEE_MASK_FLAG_NO_UI`: no error dialog of the shell's own.
#[cfg(any(windows, test))]
const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;

/// Mask for the file type's default verb: no shell UI, so the caller learns the reason itself.
#[cfg(any(windows, test))]
const DEFAULT_VERB_MASK: u32 = SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC;
/// Mask for the `openas` fallback: the picker is UI, and `openas` is a context-menu verb.
#[cfg(any(windows, test))]
const OPEN_AS_MASK: u32 = SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC;

impl ShellOpenError {
    /// Maps a Win32 error code from `ShellExecuteExW` to a reason a person can act on.
    pub fn from_win32(code: u32) -> Self {
        match code {
            ERROR_NO_ASSOCIATION => Self::NoAssociation,
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_INVALID_DRIVE | ERROR_NOT_READY
            | ERROR_BAD_NETPATH | ERROR_DEV_NOT_EXIST => Self::NotFound,
            ERROR_ACCESS_DENIED => Self::AccessDenied,
            ERROR_CANCELLED => Self::Cancelled,
            other => Self::Other(other),
        }
    }
}

/// Returns the Win32 error code wrapped in an `HRESULT` built with `HRESULT_FROM_WIN32`
/// (facility 7, severity bit set). Any other `HRESULT` is returned as its unsigned bits.
pub fn win32_code_from_hresult(hresult: i32) -> u32 {
    let bits = u32::from_ne_bytes(hresult.to_ne_bytes());
    if bits & 0xFFFF_0000 == 0x8007_0000 {
        bits & 0xFFFF
    } else {
        bits
    }
}

/// Opens `path` in its default app (the file type's default verb). When no app is associated,
/// asks Windows to show its own "How do you want to open this file?" picker and counts that as
/// opened. Returns once the shell has started the app or shown the picker; it never waits for
/// the app itself.
///
/// The call runs on a short-lived thread of its own with COM initialised single-threaded, as the
/// shell requires for extensions it may load.
#[cfg(windows)]
pub fn open_path(path: &std::path::Path) -> Result<(), ShellOpenError> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(ShellOpenError::Other(ERROR_INVALID_NAME));
    }
    wide.push(0);
    let worker = std::thread::Builder::new()
        .name("legion-shell-open".to_owned())
        .spawn(move || platform::open_on_sta_thread(&wide))
        .map_err(|_| ShellOpenError::Other(0))?;
    worker.join().unwrap_or(Err(ShellOpenError::Other(0)))
}

#[cfg(windows)]
mod platform {
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{BOOL, PCWSTR, w};
    use windows_sys::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW};

    use super::{DEFAULT_VERB_MASK, OPEN_AS_MASK, ShellOpenError, win32_code_from_hresult};

    /// Runs the default verb, then `openas` when no app is associated, on the calling thread.
    #[allow(unsafe_code)]
    pub(super) fn open_on_sta_thread(wide_path: &[u16]) -> Result<(), ShellOpenError> {
        // SAFETY: plain COM initialisation of this freshly spawned thread; it is balanced by
        // `CoUninitialize` below only when it succeeded.
        let com =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let result = match execute(wide_path, PCWSTR::null(), DEFAULT_VERB_MASK) {
            Err(ShellOpenError::NoAssociation) => execute(wide_path, w!("openas"), OPEN_AS_MASK),
            other => other,
        };
        if com.is_ok() {
            // SAFETY: balances the successful `CoInitializeEx` on this same thread.
            unsafe { CoUninitialize() };
        }
        result
    }

    /// One `ShellExecuteExW` call with `verb` (null selects the file type's default verb).
    #[allow(unsafe_code)]
    fn execute(wide_path: &[u16], verb: PCWSTR, mask: u32) -> Result<(), ShellOpenError> {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).unwrap_or(0),
            fMask: mask,
            lpVerb: verb.as_ptr(),
            lpFile: wide_path.as_ptr(),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: `info` is a fully initialised `SHELLEXECUTEINFOW` with the correct `cbSize`;
        // `lpFile` points at `wide_path`, a NUL-terminated UTF-16 buffer that outlives the call,
        // and `lpVerb` is null or a static NUL-terminated literal. No process handle is requested,
        // so nothing needs closing afterwards.
        BOOL(unsafe { ShellExecuteExW(&mut info) })
            .ok()
            .map_err(|err| ShellOpenError::from_win32(win32_code_from_hresult(err.code().0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_codes_map_to_reasons_a_person_can_act_on() {
        assert_eq!(
            ShellOpenError::from_win32(1155),
            ShellOpenError::NoAssociation
        );
        for gone in [2, 3, 15, 21, 53, 55] {
            assert_eq!(ShellOpenError::from_win32(gone), ShellOpenError::NotFound);
        }
        assert_eq!(ShellOpenError::from_win32(5), ShellOpenError::AccessDenied);
        assert_eq!(ShellOpenError::from_win32(1223), ShellOpenError::Cancelled);
        assert_eq!(ShellOpenError::from_win32(740), ShellOpenError::Other(740));
        assert_eq!(ShellOpenError::from_win32(0), ShellOpenError::Other(0));
    }

    #[test]
    fn the_open_with_picker_may_show_ui_and_runs_as_a_context_menu_verb() {
        assert_eq!(OPEN_AS_MASK & SEE_MASK_FLAG_NO_UI, 0, "the picker is UI");
        assert_eq!(OPEN_AS_MASK & SEE_MASK_INVOKEIDLIST, SEE_MASK_INVOKEIDLIST);
        assert_eq!(DEFAULT_VERB_MASK & SEE_MASK_FLAG_NO_UI, SEE_MASK_FLAG_NO_UI);
        assert_eq!(DEFAULT_VERB_MASK & SEE_MASK_INVOKEIDLIST, 0);
        for mask in [OPEN_AS_MASK, DEFAULT_VERB_MASK] {
            assert_eq!(mask & SEE_MASK_NOASYNC, SEE_MASK_NOASYNC);
        }
    }

    #[cfg(windows)]
    #[test]
    fn mask_values_match_the_windows_headers() {
        use windows_sys::Win32::UI::Shell as shell;
        assert_eq!(SEE_MASK_INVOKEIDLIST, shell::SEE_MASK_INVOKEIDLIST);
        assert_eq!(SEE_MASK_NOASYNC, shell::SEE_MASK_NOASYNC);
        assert_eq!(SEE_MASK_FLAG_NO_UI, shell::SEE_MASK_FLAG_NO_UI);
    }

    #[test]
    fn hresult_from_win32_unwraps_to_the_win32_code() {
        // HRESULT_FROM_WIN32(ERROR_NO_ASSOCIATION) = 0x80070483.
        assert_eq!(win32_code_from_hresult(0x8007_0483_u32 as i32), 1155);
        // HRESULT_FROM_WIN32(ERROR_CANCELLED) = 0x800704C7.
        assert_eq!(win32_code_from_hresult(0x8007_04C7_u32 as i32), 1223);
        // E_FAIL is not a wrapped Win32 code and passes through unchanged.
        assert_eq!(win32_code_from_hresult(0x8000_4005_u32 as i32), 0x8000_4005);
        assert_eq!(
            ShellOpenError::from_win32(win32_code_from_hresult(0x8007_0002_u32 as i32)),
            ShellOpenError::NotFound
        );
    }
}
