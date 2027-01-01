//! Sends packets of UDP forwards on without taking a few lost ones for a full line. It has no rule
//! of its own yet: every connection gets the usual one.

use std::sync::Arc;

use noq_proto::congestion::{ControllerFactory, CubicConfig};

/// The controller for a connection that carries packets.
pub(crate) fn controller() -> Arc<dyn ControllerFactory + Send + Sync> {
    Arc::new(CubicConfig::default())
}
