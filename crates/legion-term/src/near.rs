//! The caller's half of a terminal or a program on another machine. It dials again by itself after a
//! cut, sends again what the other side has not taken, and goes on where the output stopped.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use legion_proto::ErrorBody;
use legion_wire::hold::{HoldOk, HoldOpen};
use legion_wire::{Dialer, PeerRef};

use crate::not_yet;

/// An open terminal or program under [`view`](crate::view) and [`exec`](crate::exec). None can be
/// opened yet.
#[derive(Debug)]
pub struct NearHold {
    none: Infallible,
}

impl NearHold {
    /// Opens it, trying again with the same viewer until `wait` is over, so that a start is never
    /// made twice.
    pub async fn open(
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        open: HoldOpen,
        wait: Duration,
    ) -> Result<NearHold, ErrorBody> {
        let _ = (dialer, to, open, wait);
        Err(not_yet())
    }

    /// What the other side answered when it was opened.
    pub fn ok(&self) -> &HoldOk {
        match self.none {}
    }
}
