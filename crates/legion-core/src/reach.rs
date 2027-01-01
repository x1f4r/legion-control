//! `reach.toml`: the services this machine offers by name, and who may reach them.
//!
//! Only the seam: this version neither reads nor writes the file, and grants nothing.

use jiff::Timestamp;
use legion_proto::ErrorBody;
use legion_wire::pipe::Target;
use legion_wire::{PeerKey, not_yet};

use crate::config::ConfigStore;

/// How a service is spoken to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    /// Bytes.
    Tcp,
    /// Web pages, which the web front can serve under a name of their own.
    Http,
    /// Packets.
    Udp,
}

/// Something on this machine, under a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    /// Its name.
    pub name: String,
    /// Where it is.
    pub target: Target,
    /// How it is spoken to.
    pub kind: ServiceKind,
    /// The host name it wants to be called by, if it is a web page.
    pub host: Option<String>,
}

/// Who may reach a service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceGrant {
    /// Who.
    pub principal: String,
    /// Which.
    pub service: String,
    /// Until when.
    pub until: Option<Timestamp>,
    /// The machines or devices this was asked from, none for this machine itself.
    pub by: Vec<PeerKey>,
}

/// What [`Reach::allows`] lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allowed {
    /// What is dialled.
    pub dial: Target,
    /// The service it belongs to.
    pub service: Option<String>,
    /// The host name that service wants to be called by.
    pub host: Option<String>,
}

/// The whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// What there is.
    pub services: Vec<Service>,
    /// Who may reach it. The owner needs none of these.
    pub grants: Vec<ServiceGrant>,
}

impl Reach {
    /// Reads the file.
    pub fn load(store: &ConfigStore) -> Result<Reach, ErrorBody> {
        let _ = store;
        Err(not_yet("offer services to other machines"))
    }

    /// Changes the file under its lock, from what is on disk then, and keeps its comments.
    pub fn edit<T>(
        store: &ConfigStore,
        change: impl FnOnce(&mut Reach) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let _ = (store, change);
        Err(not_yet("offer services to other machines"))
    }

    /// The service with this name.
    pub fn service(&self, name: &str) -> Option<&Service> {
        self.services.iter().find(|service| service.name == name)
    }

    /// Whether `principal` may reach `target`, and where that is. `owner` says whether its role is
    /// the one of the owner.
    pub fn allows(
        &self,
        principal: &str,
        owner: bool,
        target: &Target,
        now: Timestamp,
    ) -> Result<Allowed, ErrorBody> {
        let _ = (principal, owner, target, now);
        Err(not_yet("offer services to other machines"))
    }
}
