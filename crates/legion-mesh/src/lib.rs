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
mod guest;
mod low_queue;
mod near_udp;
mod one_peer;
mod status;
mod steady;
mod stream;
#[cfg(feature = "testing")]
pub mod testing;

pub use admission::{Admission, Admitted, Heard};
pub use endpoint::{
    LOG_FILTER, Limits, MeshConfig, MeshControl, MeshEndpoint, MeshError, RelaySpec,
};
pub use guest::GuestNear;
pub use near_udp::{UdpNote, near_udp};
pub use one_peer::OnePeer;
pub use status::{LinkState, LinkStatus};
pub use stream::{Peer, StreamHandler};
