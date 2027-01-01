//! Platform-specific process, file, and locking primitives for Legion.
//!
//! Higher-level crates call into this crate so OS differences between Linux, macOS, and Windows
//! remain isolated behind a uniform API with no scattered `cfg` branches above this layer.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod atomic;
pub mod capped_alloc;
pub mod clock;
pub mod detach;
pub mod display_awake;
mod error;
pub mod file_id;
pub mod fs_kind;
pub mod hardware;
#[cfg(any(target_os = "ios", test))]
pub mod ios_bridge;
pub mod lock;
pub mod mem_limit;
pub mod mounts;
pub mod net_addr;
pub mod open_regular;
pub mod pipe;
pub mod procid;
pub mod run;
pub mod sandbox;
pub mod shell;
pub mod shell_open;
pub mod toast;
pub mod user;
pub mod webview2;
#[cfg(windows)]
mod win_proc;
pub mod window_frame;

pub use error::{OsError, Result};
