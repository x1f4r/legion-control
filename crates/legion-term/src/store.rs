//! The records of holders: a directory for each, also for some days after its program has ended.
//!
//! Only the seam: there are none yet.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::hold::{HoldExit, HoldKind, Mode, Share};
use legion_wire::{Frame, PeerKey, clean};
use serde::{Deserialize, Serialize};

/// What `hold.json` says about a terminal or a program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldRecord {
    /// The version of this record.
    pub v: u32,
    /// Its id.
    pub id: String,
    /// The name it was given.
    #[serde(default)]
    pub name: Option<String>,
    /// A terminal or pipes.
    pub kind: HoldKind,
    /// The principal it belongs to.
    pub owner: String,
    /// The viewer that started it.
    pub viewer: String,
    /// It was started for an ssh session, and ends with that.
    #[serde(default)]
    pub ssh: bool,
    /// The machines and devices the start came from, none for this machine.
    #[serde(default)]
    pub by: Vec<PeerKey>,
    /// The first word of what runs. Never its arguments, which may hold secrets.
    pub program: String,
    /// When it was started (RFC 3339).
    pub started: String,
    /// The process that holds it.
    pub pid: u32,
    /// The version of legion that process runs.
    pub build: String,
    /// Who else may look.
    #[serde(default)]
    pub shared: Vec<Share>,
    /// The title the program gave its window.
    #[serde(default)]
    pub title: Option<String>,
}

/// How it is with a terminal or a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldRun {
    /// Its program runs.
    Running,
    /// Its program ended.
    Exited(HoldExit),
    /// Its holder is gone and nobody knows how the program ended: a crash, or a restart of the
    /// machine.
    Interrupted,
}

/// A terminal or a program, running or ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldInfo {
    /// Its directory, which names it for [`client`](crate::client).
    pub dir: PathBuf,
    /// What is known of it.
    pub record: HoldRecord,
    /// How it is.
    pub run: HoldRun,
}

/// Every one of this machine, the newest first. `state` is the state directory of the node.
pub fn list(state: &Path) -> Vec<HoldInfo> {
    let _ = state;
    Vec::new()
}

/// The one with this id or name.
pub fn find(state: &Path, id_or_name: &str) -> Result<HoldInfo, ErrorBody> {
    let _ = state;
    Err(ErrorBody::new(
        ErrorCode::NotFound,
        format!("There is no terminal called {:?}.", clean(id_or_name)),
    )
    .with_hint("`legion term.list` shows the terminals there are."))
}

/// The one that this viewer started, so that a start that is repeated after a cut finds it. Whether
/// the caller may have it is asked with [`allowed`].
pub fn by_viewer(state: &Path, viewer: &str) -> Option<HoldInfo> {
    let _ = (state, viewer);
    None
}

/// What a viewer of an ended one gets in place of a holder: its introduction, the last screen, and
/// how the program ended.
pub fn ended_frames(info: &HoldInfo) -> Vec<Frame> {
    let _ = info;
    Vec::new()
}

/// What `principal` may do with it: everything as its owner or the one of the machine, and otherwise
/// what it is shared for. Nobody gets anything yet.
pub fn allowed(info: &HoldInfo, principal: &str, owner: bool, now: Timestamp) -> Option<Mode> {
    let _ = (info, principal, owner, now);
    None
}

/// Takes away the records of those that ended long ago.
pub fn sweep(state: &Path, now: Timestamp) {
    let _ = (state, now);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_of_an_older_version_still_reads() {
        let text = r#"{"v":1,"id":"k3f9q2ab","kind":"tty","owner":"owner","viewer":"0011223344556677",
            "program":"bash","started":"2027-01-01T00:00:00Z","pid":7,"build":"0.2.1","later":true}"#;
        let record: HoldRecord = serde_json::from_str(text).unwrap();
        assert_eq!(record.kind, HoldKind::Tty);
        assert!(record.by.is_empty() && record.shared.is_empty() && !record.ssh);
        let again = serde_json::to_string(&record).unwrap();
        assert_eq!(serde_json::from_str::<HoldRecord>(&again).unwrap(), record);
    }
}
