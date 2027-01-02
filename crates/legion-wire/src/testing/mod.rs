//! Far sides for tests, without a network that could not be cut at the right moment.

mod mem_dialer;
mod udp_link;

pub use mem_dialer::{MemDatagrams, MemDialer};
pub use udp_link::UdpLink;
