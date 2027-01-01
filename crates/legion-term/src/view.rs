//! `legion term`: the terminal of this window, used for one on another machine.

use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::hold::{HoldExit, HoldOpen};
use legion_wire::{Dialer, PeerRef};

use crate::not_yet;

/// How a terminal is looked at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewOptions {
    /// The character that, typed after Enter, begins a command to the viewer itself. Without one,
    /// every key goes to the program.
    pub escape: Option<char>,
}

impl Default for ViewOptions {
    /// As `ssh` does it: `~.` leaves.
    fn default() -> ViewOptions {
        ViewOptions { escape: Some('~') }
    }
}

/// How looking at a terminal ended.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewEnd {
    /// The program ended.
    Exit(HoldExit),
    /// The person detached. The program goes on.
    Detached,
    /// The person left while the other machine was out of reach.
    Left,
    /// It could not be opened, or it is gone.
    Gone(ErrorBody),
}

/// Shows a terminal in this window until the program ends or the person leaves.
pub async fn view(
    dialer: Arc<dyn Dialer>,
    to: PeerRef,
    open: HoldOpen,
    options: ViewOptions,
) -> ViewEnd {
    let _ = (dialer, to, open, options);
    ViewEnd::Gone(not_yet())
}
