//! The commands that are not tools, one file for each: its help, and what it does.
//!
//! [`VERBS`](crate::args::VERBS) lists them. Each gets the words behind its name as they were typed.

use std::pin::Pin;
use std::process::ExitCode;

use legion_core::Paths;

pub mod bridge;
pub mod connect;
pub mod exec;
pub mod fwd;
pub mod guard;
pub mod guest;
pub mod hold;
pub mod join;
pub mod node;
pub mod proxy;
pub mod relay;
pub mod service;
pub mod sftp;
pub mod ssh_config;
pub mod term;
pub mod web;

/// What a command does while it runs.
pub type Run = Pin<Box<dyn Future<Output = ExitCode>>>;

/// A command that is not a tool.
#[derive(Debug)]
pub struct Verb {
    /// `legion help <command>`.
    pub help: &'static str,
    /// Runs it with the words behind its name.
    pub run: fn(Vec<String>, Paths) -> Run,
}

/// Says that this version has the command and not yet what it does.
fn not_yet(what: &str) -> ExitCode {
    crate::failed(&legion_wire::not_yet(what), false)
}

/// The same for a command whose output belongs to another program, which must not find our words
/// in it.
fn not_yet_aside(what: &str) -> ExitCode {
    crate::err(&crate::render::error(&legion_wire::not_yet(what)));
    ExitCode::from(crate::FAILED)
}
