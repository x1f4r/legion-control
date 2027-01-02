//! The near side of a guest: an endpoint with his own key, which knows the one guest door of his
//! invitation.
//!
//! Only the seam: this version opens none, and says so.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use legion_proto::ErrorBody;
use legion_wire::control::HelloMsg;
use legion_wire::guest_code::GuestCode;
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef, not_yet};

/// The connection of a guest with the door that invited him.
#[derive(Debug)]
pub struct GuestNear {
    none: Infallible,
}

impl GuestNear {
    /// Connects with the guest's own key, whose `seed` the caller has stored before. At the first use
    /// of the invitation its temporary key hands the access over to it.
    pub async fn open(code: &GuestCode, seed: &[u8; 32]) -> Result<Arc<GuestNear>, ErrorBody> {
        let _ = (code, seed);
        Err(not_yet("use an invitation as a guest"))
    }

    /// What the door said of the service or terminal behind it.
    pub fn hello(&self) -> Arc<HelloMsg> {
        match self.none {}
    }
}

impl Dialer for GuestNear {
    /// Opens a stream to the door, whatever machine is named.
    fn open<'a>(
        &'a self,
        _: &'a PeerRef,
        _: Kind,
        _: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        match self.none {}
    }

    fn path<'a>(&'a self, _: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        match self.none {}
    }
}
