//! Platform-specific process, file, and locking primitives for Legion.
//!
//! Higher-level crates call into this crate so OS differences between Linux, macOS, and Windows
//! remain isolated behind a uniform API with no scattered `cfg` branches above this layer.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod atomic;
pub mod capped_alloc;
pub mod cgroup;
pub mod clock;
pub mod console;
pub mod detach;
pub mod display_awake;
mod error;
pub mod file_id;
pub mod fs_kind;
pub mod guard_child;
pub mod hardware;
pub mod ipc;
pub mod lock;
pub mod login;
pub mod mem_limit;
pub mod mounts;
pub mod net_addr;
pub mod oom;
pub mod open_regular;
pub mod pipe;
pub mod private;
pub mod procid;
pub mod protected;
pub mod pty;
pub mod run;
pub mod sandbox;
pub mod service_install;
pub mod shell;
pub mod shell_open;
pub mod user;
pub mod wake;
pub mod webview2;
#[cfg(windows)]
mod win_proc;

pub use error::{OsError, Result};
