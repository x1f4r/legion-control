//! Who the relay lets through.
//!
//! Only the seam: it takes no list and lets nobody through.
#![cfg_attr(not(test), expect(dead_code, reason = "no relay runs yet"))]

use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::peers::RelayList;
use legion_wire::{PeerKey, not_yet};
use tokio::sync::watch;

/// The keys on the lists that machines have sent, and of their guests. Every clone is the same.
#[derive(Clone, Debug)]
pub(crate) struct RelayKeys {
    changed: Arc<watch::Sender<u64>>,
}

impl RelayKeys {
    /// Lets nobody through yet.
    pub(crate) fn new() -> RelayKeys {
        RelayKeys {
            changed: Arc::new(watch::Sender::new(0)),
        }
    }

    /// Takes a list that was opened with the key of the fleet, if it ranks above the one that is
    /// here, and the guests and temporary keys that the machine `from` lets in for a while. Gives the
    /// keys that never come back, which tells the machine that they were taken.
    pub(crate) fn take(&self, list: RelayList, from: &PeerKey) -> Result<Vec<PeerKey>, ErrorBody> {
        let _ = (list, from);
        Err(not_yet("run a relay"))
    }

    /// Whether this key may connect.
    pub(crate) fn admits(&self, key: &PeerKey) -> bool {
        let _ = key;
        false
    }

    /// Counts up whenever somebody may have lost his place, so that the connections are looked
    /// through.
    pub(crate) fn changed(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_gets_through_without_a_list() {
        let keys = RelayKeys::new();
        let key = PeerKey([1; 32]);
        assert!(!keys.admits(&key));
        let list = RelayList {
            v: 1,
            relay: String::new(),
            relay_sig: String::new(),
            until: Vec::new(),
        };
        assert!(keys.take(list, &key).is_err());
        assert!(!keys.changed().has_changed().unwrap());
    }
}
