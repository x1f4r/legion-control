//! Which controller decides how much of a connection may be under way.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "no endpoint makes a connection yet")
)]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use noq_proto::congestion::ControllerFactory;

use crate::{low_queue, steady};

/// What a connection carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Load {
    /// Streams.
    Streams,
    /// The packets of UDP forwards.
    Packets,
}

/// The controller for a connection whose load is known, as it is for one that this side dials.
/// `terminal` says whether a terminal is attached anywhere on this machine, and `relay` whether the
/// packets of this connection go through a relay right now. Both may change while it lives.
pub(crate) fn controller(
    load: Load,
    terminal: Arc<AtomicBool>,
    relay: Arc<AtomicBool>,
) -> Arc<dyn ControllerFactory + Send + Sync> {
    match load {
        Load::Streams => low_queue::controller(terminal),
        Load::Packets => steady::controller(relay),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn every_load_has_a_controller_that_lets_something_through() {
        for load in [Load::Streams, Load::Packets] {
            for (terminal, relay) in [(false, false), (false, true), (true, false), (true, true)] {
                let flag = |on| Arc::new(AtomicBool::new(on));
                let factory = controller(load, flag(terminal), flag(relay));
                let built = factory.build(Instant::now(), 1200);
                assert!(built.window() >= 2 * 1200, "{load:?} {terminal} {relay}");
            }
        }
    }
}
