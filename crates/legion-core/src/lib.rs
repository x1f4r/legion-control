//! A Legion node: the tool registry, the context a tool runs in, policy, the audit log,
//! configuration and the directories it all lives in.
//!
//! Every door hands its calls to [`Node::call`], which decides who the call acts as, checks the
//! policy, runs the tool and records the call. A tool family adds its tools to a [`Registry`] with
//! [`Registry::add_fn`]; a tool reads what it needs from its [`Ctx`].

pub mod audit;
pub mod config;
mod ctx;
pub mod exe;
mod glob;
pub mod guests;
pub mod local_node;
pub mod media;
pub mod mesh_config;
mod node;
pub mod paths;
pub mod peers;
mod pinned;
pub mod policy;
pub mod reach;
mod registry;
mod route;
pub mod schema;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tokens;
mod tool;

pub use config::{ConfigStore, Document};
pub use ctx::{CallPeer, Ctx, Door, Event, EventSink};
pub use exe::{current_exe, record_current_exe, validate_recorded_exe};
pub use local_node::LocalNode;
pub use node::{
    CANCEL_GRACE, Call, Caller, Node, VERSION, build, format_version_line, record_build,
};
pub use paths::Paths;
pub use peers::{MachineKey, PeerBook};
pub use pinned::Pinned;
pub use policy::{Access, CreateKind, Grant, Place, Policy, ProtectedFilter, SECRET_LOCATIONS};
pub use registry::{DocumentInfo, Registry, SourceCheck, ToolSource, is_tool_name};
pub use route::{
    ContentError, ContentRequest, Local, MachineEffects, OpenedContent, RouteOutcome, Router,
    open_local_content,
};
pub use tool::{BoxFuture, Handler, LazySpec, NoArgs, Tool, ToolError, input_schema, parse_args};

/// Keys and names of other machines, as the mesh writes them.
pub use legion_wire::PeerKey;

/// The wire types, so a tool family needs only this crate.
pub use legion_proto as proto;
pub use tokio_util::sync::CancellationToken;
