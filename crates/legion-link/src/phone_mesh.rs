//! Machines reached over the mesh, by their keys, from an app on a phone.
//!
//! Only the seam: there is no endpoint yet, so an app keeps using ssh.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use legion_mesh::{Admission, MeshConfig};
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef, not_yet};

/// The mesh as an app uses it. It owns the one endpoint of the process, since two endpoints with one
/// key would push each other off a relay, and it alone decides when that endpoint is there: a phone
/// suspends its apps, and changes its network under them.
#[derive(Clone)]
pub struct PhoneMesh {
    make: Arc<dyn Fn() -> MeshConfig + Send + Sync>,
    admission: Arc<dyn Admission>,
}

impl PhoneMesh {
    /// The mesh for an app. `make` gives the configuration each time an endpoint is made, as the
    /// relays and the key are then. Nothing is opened here.
    pub fn new(
        make: Arc<dyn Fn() -> MeshConfig + Send + Sync>,
        admission: Arc<dyn Admission>,
    ) -> PhoneMesh {
        PhoneMesh { make, admission }
    }

    /// The network changed, as from Wi-Fi to mobile data, or the app came back to the front. Comes
    /// back when the connections were looked at; a second call in the meantime makes one more round.
    pub async fn moved(&self) {}

    /// The app is about to be suspended: closes the endpoint, so that nobody takes the phone for
    /// reachable. The next stream or [`moved`](PhoneMesh::moved) opens it again.
    pub async fn suspend(&self) {}
}

impl fmt::Debug for PhoneMesh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Neither is asked here: the configuration holds the key.
        let _ = (&self.make, &self.admission);
        f.debug_struct("PhoneMesh").finish_non_exhaustive()
    }
}

impl Dialer for PhoneMesh {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        let _ = (to, kind, wait);
        let message = not_yet("reach machines by their keys from an app").message;
        Box::pin(std::future::ready(Err(DialError::Io { message })))
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        let _ = to;
        Box::pin(std::future::ready(None))
    }
}
