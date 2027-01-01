//! The node of this machine, as the other programs of the same account reach it: over its local
//! socket.
//!
//! Only the seam: there is no such node yet, so every question is answered as if it did not run,
//! and a caller goes the way it went before.

use std::path::PathBuf;
use std::time::Duration;

use legion_proto::ErrorBody;
use legion_wire::local::{NodeEvent, SelfOp};
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef, not_yet};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::paths::Paths;

/// The way to the node of this machine. Cheap to make: nothing is opened before it is asked.
#[derive(Clone, Debug)]
pub struct LocalNode {
    socket: PathBuf,
}

impl LocalNode {
    /// The node that keeps its state in these directories.
    pub fn new(paths: &Paths) -> LocalNode {
        LocalNode {
            socket: paths.state_dir().join("node").join("node.sock"),
        }
    }

    /// Where its socket is.
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Whether it runs.
    pub fn is_running(&self) -> bool {
        false
    }

    /// Asks the node itself something.
    pub async fn ask(&self, op: &SelfOp) -> Result<Value, ErrorBody> {
        let _ = op;
        Err(not_yet("run a node on this machine"))
    }

    /// What happens around the node from now on, until the receiver is dropped or the node ends.
    pub async fn watch(&self) -> Result<mpsc::Receiver<NodeEvent>, ErrorBody> {
        Err(not_yet("run a node on this machine"))
    }
}

impl Dialer for LocalNode {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        let _ = (to, kind, wait);
        Box::pin(std::future::ready(Err(DialError::NoNode)))
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        let _ = to;
        Box::pin(std::future::ready(None))
    }
}
