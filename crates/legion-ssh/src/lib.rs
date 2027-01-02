//! An ssh server at the caller, spoken to over stdin and stdout by an unchanged `ssh`, `scp`, `git`
//! or `rsync`. What they ask for becomes streams to another machine: a command, a terminal, a
//! forward. No sshd has to run there, and no key of ssh is involved beyond this machine.
//!
//! Only the seam: [`serve`] says that it cannot yet.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use legion_proto::ErrorBody;
use legion_wire::{BoxRead, BoxWrite, Dialer, PeerRef, not_yet};
use zeroize::Zeroizing;

// The server will stand on them. Named already, so that every build shows whether it can be made for
// that system.
use legion_term as _;
use russh as _;

/// Where the streams of a session go, and as whom.
pub struct SshTarget {
    /// How machines are reached.
    pub dialer: Arc<dyn Dialer>,
    /// The machine the client wants.
    pub to: PeerRef,
    /// The principal everything is opened as.
    pub as_principal: String,
    /// The secret half of the host key this server shows. It follows from the key of this machine.
    pub host_seed: Zeroizing<[u8; 32]>,
    /// How long a session may be cut before the client is told that it is over.
    pub away_max: Duration,
    /// Say nothing about a cut in the error output of the client.
    pub quiet: bool,
}

impl std::fmt::Debug for SshTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshTarget")
            .field("to", &self.to)
            .field("as_principal", &self.as_principal)
            .field("away_max", &self.away_max)
            .field("quiet", &self.quiet)
            .finish_non_exhaustive()
    }
}

/// Serves one ssh connection until the client closes it.
pub async fn serve(stdin: BoxRead, stdout: BoxWrite, target: SshTarget) -> Result<(), ErrorBody> {
    let _ = (stdin, stdout, target);
    Err(not_yet("serve ssh programs by itself"))
}
