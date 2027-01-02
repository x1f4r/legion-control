//! Notices that the machine was asleep, and keeps it awake.
//!
//! Only the seam: it notices nothing yet, and lets the machine sleep.

use std::io;
use std::time::Duration;

/// Compares a clock that goes on during sleep with one that stops: on Linux `CLOCK_BOOTTIME` with
/// `CLOCK_MONOTONIC`, on macOS `CLOCK_MONOTONIC_RAW` with `CLOCK_UPTIME_RAW`, and on Windows
/// `GetTickCount64` with `QueryUnbiasedInterruptTime`. The clocks of the standard library do not say
/// which of the two they are.
#[derive(Debug, Default)]
pub struct WakeClock {}

impl WakeClock {
    /// Starts to compare now.
    pub fn new() -> WakeClock {
        WakeClock {}
    }

    /// How long the machine slept since the last look, if it did, or if the last look is much longer
    /// ago than it should be.
    pub fn slept(&mut self) -> Option<Duration> {
        None
    }
}

/// A time in milliseconds that stands still while the machine sleeps, by the second clock of each
/// pair of [`WakeClock`]. Only the difference of two of them means something. No clock is read yet,
/// so it is always 0.
pub fn awake_ms() -> u64 {
    0
}

/// Keeps the machine from falling asleep by itself while it is switched on. Its screen may go dark,
/// and a person can still send it to sleep. Dropping it ends that. Only Windows needs it, where a
/// program that serves others does not count as use.
#[derive(Debug)]
pub struct StayAwake {}

impl StayAwake {
    /// Makes one that is switched off. `reason` is what Windows shows to whoever asks what keeps the
    /// machine awake.
    pub fn new(reason: &str) -> io::Result<StayAwake> {
        let _ = reason;
        Ok(StayAwake {})
    }

    /// Switches it on or off.
    pub fn set(&self, on: bool) -> io::Result<()> {
        let _ = on;
        Ok(())
    }
}
