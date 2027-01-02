//! The side that only dials, and only one machine.

use std::sync::Arc;

use legion_wire::control::{HelloMsg, new_instance};
use legion_wire::{BoxFuture, Code, PeerKey, PeerRef, StreamIo, VERSION};
use tokio_util::sync::CancellationToken;

use crate::{Admission, Admitted, Heard, Peer, StreamHandler};

/// Knows one machine and lets nobody in. For an endpoint with the temporary key of an invitation,
/// which asks the one machine that the line names.
#[derive(Debug)]
pub struct OnePeer {
    key: PeerKey,
    addrs: Vec<String>,
    instance: String,
}

impl OnePeer {
    /// Knows the machine with this key, which may be found at these addresses.
    pub fn new(key: PeerKey, addrs: Vec<String>) -> OnePeer {
        OnePeer {
            key,
            addrs,
            // Without randomness there is no connection either, so this one is never told.
            instance: new_instance().unwrap_or_default(),
        }
    }
}

impl Admission for OnePeer {
    fn admit(&self, _: &PeerKey) -> Option<Admitted> {
        None
    }

    fn refresh(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// The one key, whatever the machine is called: a line gives no name.
    fn find(&self, _: &PeerRef) -> Vec<PeerKey> {
        vec![self.key]
    }

    fn addrs(&self, key: &PeerKey) -> Vec<String> {
        if *key == self.key {
            self.addrs.clone()
        } else {
            Vec::new()
        }
    }

    /// Nothing about this machine: the other side learns what it has to know from the claim.
    fn hello(&self, _: &PeerKey) -> HelloMsg {
        HelloMsg {
            v: VERSION,
            instance: self.instance.clone(),
            ..HelloMsg::default()
        }
    }

    fn heard(&self, _: &PeerKey, _: Heard) {}
}

impl StreamHandler for OnePeer {
    /// Serves nothing: whoever was dialled has no reason to open a stream.
    fn serve(
        &self,
        _: Arc<Peer>,
        _: u8,
        _: StreamIo,
        _: CancellationToken,
    ) -> BoxFuture<'static, Result<(), Code>> {
        Box::pin(std::future::ready(Err(Code::Unsupported)))
    }
}
