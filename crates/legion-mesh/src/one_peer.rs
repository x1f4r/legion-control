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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn it_knows_one_key_and_lets_nobody_in() {
        let (known, other) = (PeerKey([1; 32]), PeerKey([2; 32]));
        let one = OnePeer::new(known, vec!["192.0.2.10:41414".to_owned()]);
        // Whatever it is asked for, there is one machine.
        for (machine, system) in [("tower", None), ("", Some("linux".to_owned()))] {
            let machine = machine.to_owned();
            assert_eq!(one.find(&PeerRef { machine, system }), [known]);
        }
        assert_eq!(one.addrs(&known), ["192.0.2.10:41414"]);
        assert!(one.addrs(&other).is_empty());
        // Not even the one it knows: nobody has a reason to dial it.
        one.refresh().await;
        for key in [known, other] {
            assert!(one.admit(&key).is_none());
        }
        // It says what version it speaks and which process it is, and nothing of the machine.
        let hello = one.hello(&known);
        assert_eq!(hello.instance.len(), 16);
        let silent = HelloMsg {
            v: VERSION,
            instance: hello.instance.clone(),
            ..HelloMsg::default()
        };
        assert_eq!(
            serde_json::to_value(&hello).unwrap(),
            serde_json::to_value(&silent).unwrap()
        );
    }
}
