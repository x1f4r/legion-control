//! The caller's half of a pipe that outlives the stream under it, and of a listener on another
//! machine.
//!
//! Only the seam: this version opens neither, and says so.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use legion_proto::ErrorBody;
use tokio::time::Instant;

use crate::dial::{Dialer, PeerRef};
use crate::pipe::{ListenAt, Target};
use crate::{BoxRead, BoxWrite, not_yet};

/// A pipe to something on another machine. It dials again by itself after a cut and goes on where it
/// was.
#[derive(Debug)]
pub struct NearPipe {
    none: Infallible,
}

/// What happens to a pipe while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeNote {
    /// The other machine is out of reach, and the pipe waits for it.
    Away {
        /// Since when.
        since: Instant,
    },
    /// It goes on.
    Back {
        /// After how long.
        after: Duration,
    },
}

/// How a pipe ended.
#[derive(Clone, Debug, PartialEq)]
pub enum PipeEnd {
    /// Both directions are done.
    Done {
        /// How many bytes went there.
        sent: u64,
        /// How many came back.
        received: u64,
    },
    /// The other end broke the connection, and so should this one.
    Reset,
    /// It was given up.
    Lost(ErrorBody),
}

impl NearPipe {
    /// Opens a pipe to `target` on the machine `to`, as `as_principal`. `ssh` says that it belongs to
    /// an ssh program.
    pub async fn open(
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        target: Target,
        as_principal: String,
        ssh: bool,
        wait: Duration,
    ) -> Result<NearPipe, ErrorBody> {
        let _ = (dialer, to, target, as_principal, ssh, wait);
        Err(not_yet("open a pipe to another machine"))
    }

    /// Copies until both directions are done.
    pub async fn run(
        self,
        local_read: BoxRead,
        local_write: BoxWrite,
        note: impl Fn(PipeNote) + Send + 'static,
    ) -> PipeEnd {
        let _ = (local_read, local_write, note);
        match self.none {}
    }
}

/// A listener on another machine. It opens again by itself after a cut.
#[derive(Debug)]
pub struct NearListen {
    none: Infallible,
}

impl NearListen {
    /// Lets the machine `to` listen at `at`, as `as_principal`. With the same `id` as before it takes
    /// over the socket that it had there, and without one it gets a random one. `ssh` says that it
    /// belongs to an ssh program.
    #[expect(
        clippy::too_many_arguments,
        reason = "each of them is a part of what the far machine has to know, and there is one caller for each kind of listener"
    )]
    pub async fn open(
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        at: ListenAt,
        label: &str,
        id: Option<String>,
        as_principal: String,
        ssh: bool,
        wait: Duration,
    ) -> Result<NearListen, ErrorBody> {
        let _ = (dialer, to, at, label, id, as_principal, ssh, wait);
        Err(not_yet("listen on another machine"))
    }

    /// The next connection somebody made there, as the target that fetches it. Each comes once.
    pub async fn next(&mut self) -> Option<Target> {
        match self.none {}
    }

    /// Where that machine listens.
    pub fn bound(&self) -> &ListenAt {
        match self.none {}
    }

    /// Stops listening.
    pub async fn close(self) {
        match self.none {}
    }
}
