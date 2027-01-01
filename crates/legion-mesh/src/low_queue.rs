//! Keeps the queue in the network short while somebody types into a terminal, so that a key is not
//! stuck behind a transfer. It has no rule of its own yet: every connection gets the usual one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use noq_proto::congestion::{ControllerFactory, CubicConfig};

/// The controller for everything but packets. `terminal` says whether a terminal is attached
/// anywhere on this machine.
pub(crate) fn controller(terminal: Arc<AtomicBool>) -> Arc<dyn ControllerFactory + Send + Sync> {
    let _ = terminal;
    Arc::new(CubicConfig::default())
}
