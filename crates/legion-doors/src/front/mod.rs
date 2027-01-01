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
    /// It speaks TLS.
    pub tls: bool,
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

/// What a browser has to show before it gets anything.
#[derive(Clone, PartialEq, Eq)]
pub enum FrontLock {
    /// A cookie, which it gets for a ticket that is good for one use. The secret makes the cookies
    /// and the second part of every host name, so both stay the same as long as it does.
    Ticket {
        /// The secret.
        secret: [u8; 32],
    },
    /// Only this host name, which nobody else was told.
    HostName(String),
}

impl fmt::Debug for FrontLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the secret, and the name is one too.
        f.write_str(match self {
            FrontLock::Ticket { .. } => "Ticket",
            FrontLock::HostName(_) => "HostName",
        })
    }
}

/// How a front behaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontOptions {
    /// What keeps other programs and web pages out.
    pub lock: FrontLock,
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
        let secret = FrontLock::Ticket { secret: [0xab; 32] };
        let name = FrontLock::HostName("notes-tower.0011.localhost".to_owned());
        assert_eq!(format!("{secret:?} {name:?}"), "Ticket HostName");
    }
}
