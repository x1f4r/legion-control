//! Machines reached by their keys: through the node of this machine, and where that does not work
//! over ssh to the node of the other one.
//!
//! Only the seam: no node runs yet, so every machine is reached as before.

use std::sync::Arc;
use std::time::Duration;

use legion_core::{LocalNode, Paths};
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef};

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

/// Opens streams to machines of the fleet for the programs a person runs, such as `legion term`:
/// through the node of this machine.
#[derive(Debug)]
pub struct FleetDialer {
    local: LocalNode,
}

impl FleetDialer {
    /// The dialler for the fleet of these directories.
    pub fn new(paths: &Paths) -> Arc<FleetDialer> {
        Arc::new(FleetDialer {
            local: LocalNode::new(paths),
        })
    }
}

impl Dialer for FleetDialer {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        self.local.open(to, kind, wait)
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        self.local.path(to)
    }

    fn hint<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, ()> {
        self.local.hint(to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_a_node_nothing_is_reached_by_key() {
        let home = tempfile::tempdir().unwrap();
        let dialer = FleetDialer::new(&Paths::under(home.path()));
        let tower = PeerRef {
            machine: "tower".to_owned(),
            system: None,
        };
        let opened = dialer
            .open(&tower, Kind::Hold, Duration::from_secs(1))
            .await;
        assert!(matches!(opened, Err(DialError::NoNode)));
        assert!(dialer.path(&tower).await.is_none());
    }
}
