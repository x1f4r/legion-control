//! The web front: web services of other machines, each under a host name of its own on the loopback
//! of this one, for the browser of the person who sits here.
//!
//! Only the seam: [`serve`] says that it cannot yet. It knows nothing of machines and keys; a
//! [`Backend`] does, so a node, an app on a phone and a guest can all use it.

use std::fmt;
use std::sync::Arc;

use legion_core::CancellationToken;
use legion_core::proto::ErrorBody;
use legion_wire::{BoxFuture, BoxRead, BoxWrite, not_yet};
use tokio::net::TcpListener;

pub mod gate;
pub mod rule;

/// A web service somewhere in the fleet.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FrontEntry {
    /// The machine it runs on, or what a guest sees in place of one.
    pub machine: String,
    /// Its name there.
    pub service: String,
    /// Its address as seen from that machine, such as `127.0.0.1:3000`, which it is called by.
    pub address: String,
    /// The host name it wants to be called by, if that is another one.
    pub host: Option<String>,
}

/// What a front stands on.
pub trait Backend: Send + Sync + 'static {
    /// The services there are now.
    fn table(&self) -> BoxFuture<'_, Vec<FrontEntry>>;

    /// A connection to one of them.
    fn open<'a>(
        &'a self,
        entry: &'a FrontEntry,
    ) -> BoxFuture<'a, Result<(BoxRead, BoxWrite), ErrorBody>>;
}

/// How a front behaves.
#[derive(Clone, PartialEq, Eq)]
pub struct FrontOptions {
    /// What the second label of every host name is made from. Whoever knows the whole name of a
    /// service gets in, and nobody else, so the names stay the same as long as this does.
    pub secret: [u8; 32],
}

impl fmt::Debug for FrontOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the secret.
        f.debug_struct("FrontOptions").finish_non_exhaustive()
    }
}

/// Serves the services of `backend` on these sockets, which listen on the loopback, until `stop` is
/// cancelled.
pub async fn serve(
    listeners: Vec<TcpListener>,
    backend: Arc<dyn Backend>,
    options: FrontOptions,
    stop: CancellationToken,
) -> Result<(), ErrorBody> {
    let _ = (listeners, backend, options, stop);
    Err(not_yet("show web services by name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_keeps_others_out_shows_in_no_log() {
        let options = FrontOptions { secret: [0xab; 32] };
        assert_eq!(format!("{options:?}"), "FrontOptions { .. }");
    }
}
