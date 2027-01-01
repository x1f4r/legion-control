//! Terminals and programs that outlive the connection they were opened from.
//!
//! Each of them belongs to a process of its own, the holder ([`holder`]). It opens no port and knows
//! nothing of machines or policies: whoever passes a viewer on to it has decided what that viewer
//! may do. [`client`], [`store`] and [`pool`] are how the node and the tools speak to holders;
//! [`view`] and [`exec`] are the programs a person runs, on this machine or another one, over
//! [`near`].
//!
//! Only the seams so far: nothing starts a holder yet, and every function says so.

#![forbid(unsafe_code)]

pub mod client;
pub mod exec;
pub mod holder;
pub mod keys;
pub mod near;
pub mod pool;
pub mod query;
pub mod screen;
pub mod store;
pub mod view;

// The screen and the processes will stand on them. Named already, so that every build shows whether
// they can be made for that system.
use alacritty_terminal as _;
use legion_os as _;

/// What every part here answers as long as there is no holder.
fn not_yet() -> legion_proto::ErrorBody {
    legion_wire::not_yet("keep terminals open")
}
