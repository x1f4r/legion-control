//! System clock synchronisation status.
//!
//! On Linux this reads the kernel's `adjtimex(2)` status flags directly without spawning any
//! subprocess or requiring elevated privileges. On macOS and Windows it returns `None` so callers
//! rely on timestamp comparison instead.

/// Linux `adjtimex(2)` return code indicating the clock is unsynchronised (`TIME_ERROR`).
pub const LINUX_TIME_ERROR: i32 = 5;

/// Linux `timex.status` bit set when the kernel clock is unsynchronised (`STA_UNSYNC`).
pub const LINUX_STA_UNSYNC: i32 = 0x0040;

/// Classifies a Linux `adjtimex(2)` return value and `timex.status` bitfield.
///
/// Returns `None` on syscall error (`rc < 0`), `Some(false)` when either `TIME_ERROR` is returned
/// or `STA_UNSYNC` is set, and `Some(true)` otherwise.
pub fn classify_linux_adjtimex(rc: i32, status: i32) -> Option<bool> {
    if rc < 0 {
        return None;
    }
    Some(rc != LINUX_TIME_ERROR && (status & LINUX_STA_UNSYNC) == 0)
}

/// Returns whether the operating system reports that the system clock is synchronised with a time
/// service, or `None` when the platform does not expose this directly.
///
/// On Linux this makes a single read-only `adjtimex(2)` syscall (`modes = 0`). On macOS, Windows,
/// and other platforms it returns `None`.
pub fn is_synchronized() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `libc::timex` is a plain C struct; zero-initialising it sets `modes = 0` so
        // `adjtimex` performs a read-only query of kernel clock state without modifying anything.
        #[allow(unsafe_code)]
        let (rc, status) = unsafe {
            let mut tx: libc::timex = std::mem::zeroed();
            let rc = libc::adjtimex(&mut tx);
            (rc, tx.status)
        };
        classify_linux_adjtimex(rc, status)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_linux_adjtimex_handles_synced_unsynced_and_error() {
        assert_eq!(classify_linux_adjtimex(0, 0), Some(true));
        assert_eq!(classify_linux_adjtimex(0, 0x0001), Some(true));
        assert_eq!(
            classify_linux_adjtimex(LINUX_TIME_ERROR, LINUX_STA_UNSYNC),
            Some(false)
        );
        assert_eq!(classify_linux_adjtimex(0, LINUX_STA_UNSYNC), Some(false));
        assert_eq!(classify_linux_adjtimex(LINUX_TIME_ERROR, 0), Some(false));
        assert_eq!(classify_linux_adjtimex(-1, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_constants_match_libc() {
        assert_eq!(LINUX_TIME_ERROR, libc::TIME_ERROR);
        assert_eq!(LINUX_STA_UNSYNC, libc::STA_UNSYNC);
        // Live call must succeed and return a boolean without panicking.
        assert!(is_synchronized().is_some());
    }
}
