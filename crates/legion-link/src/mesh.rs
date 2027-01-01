//! Machines reached over the mesh, by their keys, from an app on a phone.
//!
//! Only the seam: there is no endpoint to put in yet, so an app keeps using ssh.

use std::sync::Arc;
use std::time::Duration;

use legion_mesh::{MeshControl, MeshEndpoint};
use legion_wire::{BoxFuture, DialError, Dialer, Kind, Opened, PathInfo, PeerRef};

/// The mesh as an app uses it. The app owns the one endpoint of its process and gives it to every
/// part that needs it, since two endpoints with one key would push each other off a relay.
#[derive(Clone, Debug)]
pub struct PhoneMesh {
    endpoint: Arc<MeshEndpoint>,
}

impl PhoneMesh {
    /// The mesh over this endpoint.
    pub fn new(endpoint: Arc<MeshEndpoint>) -> PhoneMesh {
        PhoneMesh { endpoint }
    }

    /// Looks at the network again, as after the phone went from Wi-Fi to mobile data or the app came
    /// back to the front.
    pub async fn network_changed(&self) {
        self.endpoint.network_changed().await;
    }
}

impl Dialer for PhoneMesh {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        self.endpoint.open(to, kind, wait)
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        self.endpoint.path(to)
    }

    fn hint<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, ()> {
        self.endpoint.hint(to)
    }
}
