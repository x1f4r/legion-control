//! The node: the process that is there as long as the machine runs. It answers the streams of its
//! peers, lends local programs its connections, and hands the work to children of its own, so that
//! nothing in this process parses a file, an archive or the output of a terminal. Beside it the
//! [`guard`], a much smaller process that starts it, and starts it again.
//!
//! Only the seams so far. Every part is one file with one struct and the same functions: `new`,
//! `run` for what it does in the background, `op` for what local programs ask of it, and `serve` if
//! peers open streams to it. `run.rs`, `handler.rs` and `local.rs` know them all already, so a part
//! is filled without an edit anywhere else.

#![forbid(unsafe_code)]
// An expectation and no permission: it fails as soon as nothing unused is left, and then goes.
#![expect(
    dead_code,
    reason = "the parts of the node are called by what is not built yet"
)]

mod attach;
mod children;
mod confirm;
mod ctx;
mod devices;
mod dial;
mod drain;
mod exchange;
#[cfg(test)]
mod forms;
mod forwards;
mod front;
pub mod guard;
mod guests;
mod handler;
mod join;
mod lease;
mod listen;
mod local;
mod pipes;
mod proxy;
mod run;
mod self_test;
mod status;
mod udp;

pub use run::{NodeOptions, run};
