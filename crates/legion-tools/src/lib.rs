//! The tool families built into Legion, one module per family.
//!
//! Each module has a `register(&mut Registry)` that adds its tools; [`register_all`] calls every
//! one. A new family is a new module with its own `register`, added to [`register_all`]. Tools
//! never know which door or machine a call came from beyond what their [`Ctx`](legion_core::Ctx)
//! says, so they work the same on the command line, over MCP and when forwarded from another node.

#![forbid(unsafe_code)]

pub mod agent;
pub mod audit;
pub mod binfmt;
mod caller;
pub mod device;
pub mod exec;
pub mod ext;
pub mod fav;
pub mod fav_identity;
pub mod floor;
pub mod fs;
pub mod guest;
pub mod hostkeys;
pub mod job;
pub mod meta;
pub mod net;
pub mod package;
pub mod power;
pub mod proj;
pub mod roles;
pub mod sftp;
pub mod svc;
pub mod sys;
pub mod term;
#[cfg(feature = "testing")]
pub mod testing;
pub mod token;
pub mod trust;
pub mod update;
pub mod xfer;

use legion_core::Registry;
// The `term` tools will stand on it. Named already, so that every build shows whether it can be made
// for that system.
use legion_term as _;

/// Adds every built-in family to `registry`.
pub fn register_all(registry: &mut Registry) {
    meta::register(registry);
    agent::register(registry);
    audit::register(registry);
    sys::register(registry);
    exec::register(registry);
    fs::register(registry);
    fav::register(registry);
    job::register(registry);
    proj::register(registry);
    svc::register(registry);
    xfer::register(registry);
    token::register(registry);
    device::register(registry);
    power::register(registry);
    term::register(registry);
    net::register(registry);
    guest::register(registry);
    hostkeys::register(registry);
    ext::register(registry);
    #[cfg(feature = "testing")]
    testing::register(registry);
}

/// A registry holding every built-in tool.
pub fn registry() -> Registry {
    let mut registry = Registry::new();
    register_all(&mut registry);
    registry
}
