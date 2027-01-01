//! The node of another machine, reached over ssh when the mesh does not get there.
//!
//! Only the seam.

use std::time::Duration;

use legion_core::Paths;
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef};

use crate::config::MachineEntry;

/// Opens streams through `legion bridge` at the far end of an ssh session.
#[derive(Clone, Debug)]
pub struct SshBridge {
    entry: MachineEntry,
}

impl SshBridge {
    /// The bridge to the machine that `fleet.toml` has this entry for.
    pub fn new(paths: &Paths, entry: &MachineEntry) -> SshBridge {
        let _ = paths;
        SshBridge {
            entry: entry.clone(),
        }
    }

    /// The machine it leads to.
    pub fn entry(&self) -> &MachineEntry {
        &self.entry
    }
}

impl Dialer for SshBridge {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        let _ = (to, kind, wait);
        let message = "this version of legion has no bridge over ssh yet".to_owned();
        Box::pin(std::future::ready(Err(DialError::Io { message })))
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        let _ = to;
        Box::pin(std::future::ready(None))
    }
}
