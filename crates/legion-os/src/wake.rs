//! Notices that the machine was asleep, and keeps it awake.

use std::io;
use std::time::Duration;

/// A difference below this is the work of a busy machine and not of a sleep.
const SLEPT: Duration = Duration::from_secs(5);
/// How often a [`WakeClock`] is looked at while it is needed.
const TICK: Duration = Duration::from_secs(2);

/// Compares a clock that goes on during sleep with one that stops: on Linux `CLOCK_BOOTTIME` with
/// `CLOCK_MONOTONIC`, on macOS `CLOCK_MONOTONIC_RAW` with `CLOCK_UPTIME_RAW`, and on Windows
/// `GetTickCount64` with `QueryUnbiasedInterruptTime`. The clocks of the standard library do not say
/// which of the two they are.
///
/// It is meant to be looked at every 2 s, and whenever something depends on it. Whoever stops
/// looking, because nothing needs it, makes a new one when he starts again.
#[derive(Debug)]
pub struct WakeClock {
    last: Times,
}

impl WakeClock {
    /// Starts to compare now.
    pub fn new() -> WakeClock {
        WakeClock { last: sys::times() }
    }

    /// How long the machine slept since the last look, if it did, or how much later this look comes
    /// than it should: Windows also holds programs back in a sleep in which both clocks run. Less
    /// than 5 s are not worth telling.
    pub fn slept(&mut self) -> Option<Duration> {
        self.look(sys::times())
    }

    fn look(&mut self, now: Times) -> Option<Duration> {
        let passed = now.passing.saturating_sub(self.last.passing);
        let awake = now.awake.saturating_sub(self.last.awake);
        self.last = now;
        [passed.saturating_sub(awake), passed.saturating_sub(TICK)]
            .into_iter()
            .find(|slept| *slept > SLEPT)
    }
}

impl Default for WakeClock {
    fn default() -> WakeClock {
        WakeClock::new()
    }
}

/// Both clocks at one moment.
#[derive(Clone, Copy, Debug, Default)]
struct Times {
    /// Goes on while the machine sleeps.
    passing: Duration,
    /// Stands still while the machine sleeps.
    awake: Duration,
}

/// A time in milliseconds that stands still while the machine sleeps, by the second clock of each
/// pair of [`WakeClock`]. Only the difference of two of them means something.
pub fn awake_ms() -> u64 {
    u64::try_from(sys::times().awake.as_millis()).unwrap_or(u64::MAX)
}

/// Keeps the machine from falling asleep by itself while it is switched on. Its screen may go dark,
/// and a person can still send it to sleep. Dropping it ends that. Only Windows needs it, where a
/// program that serves others does not count as use.
#[derive(Debug)]
pub struct StayAwake {
    #[cfg(windows)]
    request: sys::Request,
}

impl StayAwake {
    /// Makes one that is switched off. `reason` is what Windows shows to whoever asks what keeps the
    /// machine awake.
    pub fn new(reason: &str) -> io::Result<StayAwake> {
        #[cfg(not(windows))]
        let _ = reason;
        Ok(StayAwake {
            #[cfg(windows)]
            request: sys::Request::new(reason)?,
        })
    }

    /// Switches it on or off. To say the same twice changes nothing.
    pub fn set(&self, on: bool) -> io::Result<()> {
        #[cfg(windows)]
        self.request.set(on)?;
        #[cfg(not(windows))]
        let _ = on;
        Ok(())
    }
}

#[cfg(unix)]
mod sys {
    use std::time::Duration;

    use super::Times;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const PASSING: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const AWAKE: libc::clockid_t = libc::CLOCK_MONOTONIC;
    #[cfg(target_vendor = "apple")]
    const PASSING: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;
    #[cfg(target_vendor = "apple")]
    const AWAKE: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    // Elsewhere there is no such pair, and only a late look is noticed.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    const PASSING: libc::clockid_t = libc::CLOCK_MONOTONIC;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    const AWAKE: libc::clockid_t = libc::CLOCK_MONOTONIC;

    pub(super) fn times() -> Times {
        Times {
            passing: read(PASSING),
            awake: read(AWAKE),
        }
    }

    #[allow(unsafe_code)]
    fn read(clock: libc::clockid_t) -> Duration {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid place for the answer. The call fails only for a clock that the
        // system does not have, and then leaves the zero.
        unsafe { libc::clock_gettime(clock, &raw mut time) };
        Duration::new(
            u64::try_from(time.tv_sec).unwrap_or(0),
            u32::try_from(time.tv_nsec).unwrap_or(0),
        )
    }
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
    };
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
    use windows::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };
    use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
    use windows::core::PWSTR;

    use super::Times;

    #[allow(unsafe_code)]
    pub(super) fn times() -> Times {
        let mut awake = 0;
        // SAFETY: the first takes nothing, and `awake` is a valid place for the answer of the other,
        // which comes in units of 100 ns.
        let passing = unsafe {
            let _ = QueryUnbiasedInterruptTime(&mut awake);
            GetTickCount64()
        };
        Times {
            passing: Duration::from_millis(passing),
            awake: Duration::from_micros(awake / 10),
        }
    }

    /// A request to the power manager. It ends with its handle, also when the program dies.
    #[derive(Debug)]
    pub(super) struct Request {
        handle: HANDLE,
        /// Windows counts how often it was switched on.
        on: Mutex<bool>,
    }

    // SAFETY: a handle of the kernel may be used from any thread.
    #[allow(unsafe_code)]
    unsafe impl Send for Request {}
    // SAFETY: as above, and `on` lets one thread at a time change the request.
    #[allow(unsafe_code)]
    unsafe impl Sync for Request {}

    impl Request {
        #[allow(unsafe_code)]
        pub(super) fn new(reason: &str) -> io::Result<Request> {
            let mut reason: Vec<u16> = reason.encode_utf16().chain([0]).collect();
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(reason.as_mut_ptr()),
                },
            };
            // SAFETY: `context` and the text, which ends with a zero, live until the call returns,
            // and the system keeps a copy.
            let handle = unsafe { PowerCreateRequest(&raw const context) }?;
            Ok(Request {
                handle,
                on: Mutex::new(false),
            })
        }

        #[allow(unsafe_code)]
        pub(super) fn set(&self, on: bool) -> io::Result<()> {
            let mut now = self.on.lock().unwrap_or_else(PoisonError::into_inner);
            if *now == on {
                return Ok(());
            }
            // SAFETY: the handle is open as long as `self` lives.
            unsafe {
                if on {
                    PowerSetRequest(self.handle, PowerRequestSystemRequired)?;
                } else {
                    PowerClearRequest(self.handle, PowerRequestSystemRequired)?;
                }
            }
            *now = on;
            Ok(())
        }
    }

    impl Drop for Request {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: opened in `new` and closed only here.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(passing: u64, awake: u64) -> Times {
        Times {
            passing: Duration::from_millis(passing),
            awake: Duration::from_millis(awake),
        }
    }

    #[test]
    fn a_jump_between_the_clocks_is_a_sleep() {
        let mut clock = WakeClock {
            last: at(100_000, 40_000),
        };
        assert_eq!(clock.look(at(102_000, 42_000)), None);
        // 60 s of sleep between two looks.
        assert_eq!(
            clock.look(at(164_000, 44_000)),
            Some(Duration::from_secs(60))
        );
        // Told once.
        assert_eq!(clock.look(at(166_000, 46_000)), None);
        // 5 s are not enough, and a little more is.
        assert_eq!(clock.look(at(172_000, 47_000)), None);
        assert_eq!(
            clock.look(at(179_001, 49_000)),
            Some(Duration::from_millis(5001))
        );
    }

    #[test]
    fn a_late_look_counts_as_one_even_if_both_clocks_ran() {
        let mut clock = WakeClock { last: at(0, 0) };
        // On time, and up to 5 s late.
        assert_eq!(clock.look(at(2_000, 2_000)), None);
        assert_eq!(clock.look(at(9_000, 9_000)), None);
        assert_eq!(
            clock.look(at(39_000, 39_000)),
            Some(Duration::from_secs(28))
        );
        assert_eq!(clock.look(at(41_000, 41_000)), None);
    }

    #[test]
    fn a_clock_that_goes_back_is_no_sleep() {
        let mut clock = WakeClock {
            last: at(50_000, 50_000),
        };
        assert_eq!(clock.look(at(49_000, 51_000)), None);
    }

    #[test]
    fn the_clocks_of_this_system_run() {
        let mut clock = WakeClock::default();
        let (before, started) = (sys::times(), awake_ms());
        std::thread::sleep(Duration::from_millis(300));
        let (after, ended) = (sys::times(), awake_ms());
        let passed = after.passing - before.passing;
        let awake = after.awake - before.awake;
        for time in [passed, awake, Duration::from_millis(ended - started)] {
            // The clock of Windows goes in steps of 16 ms.
            assert!(time >= Duration::from_millis(280), "{time:?}");
        }
        // Neither can be ahead of the other by more than it slept, which was nothing.
        assert!(passed.abs_diff(awake) < Duration::from_millis(50));
        assert!(before.passing + Duration::from_millis(50) >= before.awake);
        assert_eq!(clock.slept(), None);
    }

    #[test]
    fn staying_awake_is_switched_on_and_off() {
        let awake = StayAwake::new("legion-probe").unwrap();
        for on in [true, true, false, false, true] {
            awake.set(on).unwrap();
        }
    }
}
