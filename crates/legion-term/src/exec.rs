//! `legion exec`: a program on another machine with the input and output of this one. Also what the
//! ssh server at the caller runs commands with.

use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::hold::{HoldExit, HoldStart};
use legion_wire::{BoxRead, BoxWrite, Dialer, PeerRef};
use tokio::sync::mpsc;

use crate::not_yet;

/// The input and output of the program.
pub struct ExecIo {
    /// What it reads.
    pub stdin: BoxRead,
    /// Where its output goes.
    pub stdout: BoxWrite,
    /// Where its errors go.
    pub stderr: BoxWrite,
}

/// How it ended.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecEnd {
    /// The program ended.
    Exit(HoldExit),
    /// It could not be started, or nobody knows how it ended.
    Gone(ErrorBody),
}

/// Runs a program on the machine `to`, as `as_principal`, until it ends. `signals` are names without
/// `SIG`, each passed on once.
pub async fn exec(
    dialer: Arc<dyn Dialer>,
    to: PeerRef,
    start: HoldStart,
    as_principal: String,
    io: ExecIo,
    signals: mpsc::Receiver<String>,
) -> ExecEnd {
    let _ = (dialer, to, start, as_principal, io, signals);
    ExecEnd::Gone(not_yet())
}
