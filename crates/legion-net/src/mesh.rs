//! Machines reached by their keys: through the node of this machine, and where that does not work
//! over ssh as before.
//!
//! Only the seam: no node runs yet, so every machine is reached as before.

use std::sync::Arc;

use legion_core::Paths;
use legion_wire::Dialer;

use crate::pool::{Fleet, FleetOptions};

impl Fleet {
    /// A fleet whose machines are reached through `dialer` wherever their key is known, for tests
    /// and for the node, which dials with its own endpoint. No key is known yet, so it is not
    /// asked.
    pub fn with_dialer(paths: &Paths, options: FleetOptions, dialer: Arc<dyn Dialer>) -> Fleet {
        let _ = dialer;
        Fleet::with_options(paths, options)
    }
}
