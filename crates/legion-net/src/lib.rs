//! Reaching other Legion nodes over `ssh` or custom pipe commands.
//!
//! This crate owns `fleet.toml`, the process connectors that open pipes to remote `legion rpc` and
//! `legion stream` processes, the multiplexed JSON-RPC 2.0 client session, the pooled
//! [`legion_core::Router`] implementation ([`Fleet`]), and the `fleet.*` tool family.
//!
//! Higher-level cross-machine tools (such as `fs.transfer`) depend on [`Fleet`] to reuse the
//! pooled JSON-RPC session ([`Fleet::session`], [`Fleet::call_remote`]) or open a dedicated raw
//! pipe for bulk data ([`Fleet::open_pipe`] with [`Subcommand::Stream`]).

pub mod config;
pub mod connector;
pub mod gate;
mod guard;
pub mod install;
mod join;
pub mod mesh;
pub mod pool;
pub mod power;
mod reuse;
pub mod rollout;
pub mod session;
pub mod ssh_bridge;
mod state;
pub mod stream;
mod stream_relay;
mod stream_tunnel;
pub mod sync;
pub mod tools;
pub mod transfer;
pub mod updates;

pub use config::{
    FleetFile, MachineEntry, RemoteOs, ResolvedSystem, SystemEntry, Transport, validate_mac,
    validate_machine_entry, validate_machine_name, validate_program, validate_ssh_target,
};
pub use connector::{Pipe, PipeHandle, StderrTail, Subcommand, remote_command, ssh_args};
pub use mesh::FleetDialer;
pub use pool::{Fleet, MAX_HOPS, PingOutcome};
pub use session::{CallError, Session, SessionInfo};
pub use ssh_bridge::SshBridge;
pub use tools::{DiscoveredMachine, parse_tailscale_status, register};
