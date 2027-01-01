//! A relay inside the process, for tests. Only the seam so far.

use std::convert::Infallible;
use std::io;

/// A relay on the loopback that lets everybody through. None can be started yet.
#[derive(Debug)]
pub struct TestRelay {
    none: Infallible,
}

impl TestRelay {
    /// Starts one on a free port.
    pub async fn start() -> io::Result<TestRelay> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Its URL.
    pub fn url(&self) -> &str {
        match self.none {}
    }

    /// Ends it, and with it every connection through it.
    pub async fn close(self) {
        match self.none {}
    }
}
