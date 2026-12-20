//! System clock synchronisation status.
//!
//! On Linux this reads the kernel's `adjtimex(2)` `maxerror` directly without spawning any
//! subprocess or requiring elevated privileges, matching systemd's `ntp_synced()` rule (`maxerror`
//! under 16 seconds) so time services such as `chrony` without `rtcsync` (which deliberately keep
//! `STA_UNSYNC` set) are reported accurately. On macOS and Windows it returns `None` so callers
//! rely on timestamp comparison instead.

/// Maximum kernel `timex.maxerror` (in microseconds) considered synchronised (16 seconds),
/// matching systemd's `timedatectl` / `ntp_synced()` threshold.
pub const LINUX_MAX_ERROR_US: i64 = 16_000_000;

/// Classifies a Linux `adjtimex(2)` return value and `timex.maxerror` (in microseconds).
///
/// Matches systemd's `ntp_synced()` check: returns `None` on syscall error (`rc < 0`), `Some(true)`
/// when `maxerror` is below 16 seconds (`0 <= maxerror < 16_000_000`), and `Some(false)` otherwise.
/// `STA_UNSYNC` and `TIME_ERROR` are intentionally ignored because `chrony` without `rtcsync` and
/// hypervisor-synced guests keep `STA_UNSYNC` set while maintaining a small `maxerror`.
pub fn classify_linux_adjtimex(rc: i32, maxerror_us: i64) -> Option<bool> {
    if rc < 0 {
        return None;
    }
    Some((0..LINUX_MAX_ERROR_US).contains(&maxerror_us))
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
        #[allow(unsafe_code, clippy::unnecessary_cast)]
        let (rc, maxerror_us) = unsafe {
            let mut tx: libc::timex = std::mem::zeroed();
            let rc = libc::adjtimex(&mut tx);
            (rc, tx.maxerror as i64)
        };
        classify_linux_adjtimex(rc, maxerror_us)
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
    fn classify_linux_adjtimex_uses_systemd_maxerror_threshold() {
        assert_eq!(classify_linux_adjtimex(0, 0), Some(true));
        assert_eq!(classify_linux_adjtimex(0, 883_000), Some(true));
        assert_eq!(
            classify_linux_adjtimex(0, LINUX_MAX_ERROR_US - 1),
            Some(true)
        );
        // chrony without rtcsync returns TIME_ERROR (5) with a small maxerror -> still synced.
        assert_eq!(classify_linux_adjtimex(5, 250_000), Some(true));
        // Unsynchronised kernel starts at maxerror = 16_000_000 us.
        assert_eq!(classify_linux_adjtimex(5, LINUX_MAX_ERROR_US), Some(false));
        assert_eq!(
            classify_linux_adjtimex(0, LINUX_MAX_ERROR_US + 1),
            Some(false)
        );
        assert_eq!(classify_linux_adjtimex(0, -1), Some(false));
        assert_eq!(classify_linux_adjtimex(-1, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_live_adjtimex_succeeds() {
        assert!(is_synchronized().is_some());
    }
}
