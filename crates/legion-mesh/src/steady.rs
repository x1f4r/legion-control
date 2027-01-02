//! Sends packets of UDP forwards on without taking a few lost ones for a full line. It has no rule
//! of its own yet: every connection gets the usual one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use noq_proto::congestion::{ControllerFactory, CubicConfig};

/// The controller for a connection that carries packets. `relay` says whether its packets go through
/// a relay right now, which a controller cannot see for itself.
pub(crate) fn controller(relay: Arc<AtomicBool>) -> Arc<dyn ControllerFactory + Send + Sync> {
    let _ = relay;
    Arc::new(CubicConfig::default())
}
