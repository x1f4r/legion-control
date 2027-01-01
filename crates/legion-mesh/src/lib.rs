//! Encrypted connections between machines that know each other's keys.
//!
//! Only this crate and `legion-relay` use iroh, and nothing of it shows in the types here. Everything
//! above opens streams through [`legion_wire::Dialer`] and is asked through [`Admission`] and
//! [`StreamHandler`]; what the node needs beyond that is [`MeshControl`].
//!
//! Only the seams so far: [`MeshEndpoint::bind`] says that there is no endpoint yet.

#![forbid(unsafe_code)]

mod admission;
mod congestion;
mod endpoint;
mod low_queue;
mod status;
mod steady;
mod stream;
#[cfg(feature = "testing")]
pub mod testing;

pub use admission::{Admission, Admitted, Heard};
pub use endpoint::{Limits, MeshConfig, MeshControl, MeshEndpoint, MeshError, RelaySpec};
pub use status::{LinkState, LinkStatus};
pub use stream::{Peer, StreamHandler};
