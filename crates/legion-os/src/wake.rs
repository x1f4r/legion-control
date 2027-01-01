//! Notices that the machine was asleep.
//!
//! Only the seam: it notices nothing yet.

use std::time::Duration;

/// Compares a clock that goes on during sleep with one that stops.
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
