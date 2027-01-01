//! Starting holders. One that waits for its program is kept ready, so opening a terminal costs no
//! process.

use std::path::{Path, PathBuf};

use legion_proto::ErrorBody;
use legion_wire::PeerKey;
use legion_wire::hold::HoldStart;

use crate::not_yet;
use crate::store::HoldInfo;

/// Starts holders for one node.
#[derive(Debug)]
pub struct Starter {
    state: PathBuf,
    program: PathBuf,
}

impl Starter {
    /// Keeps the directories of holders under `state`, the state directory of the node, and runs
    /// them from `program`, the file of `legion`.
    pub fn new(state: &Path, program: &Path) -> Starter {
        Starter {
            state: state.to_owned(),
            program: program.to_owned(),
        }
    }

    /// The state directory of the node.
    pub fn state(&self) -> &Path {
        &self.state
    }

    /// The program holders run.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Makes sure that one is ready. Comes back at once.
    pub fn warm(&self) {}

    /// Starts a terminal or a program for the principal `owner`, or gives the one that this viewer
    /// started before, whether it runs or has ended: a start that is repeated after a cut never runs
    /// a command twice. `by` are the machines and devices it came from.
    pub async fn start(
        &self,
        start: HoldStart,
        owner: &str,
        viewer: &str,
        by: &[PeerKey],
    ) -> Result<HoldInfo, ErrorBody> {
        let _ = (start, owner, viewer, by);
        Err(not_yet())
    }
}
