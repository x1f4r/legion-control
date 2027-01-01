//! An endpoint's control without an endpoint, for tests of the node.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use legion_wire::control::{Bye, Note};
use legion_wire::{BoxFuture, Code, DialError, Dialer, Kind, Opened, PeerKey, PeerRef, StreamIo};

use crate::{LinkStatus, MeshControl, RelaySpec};

/// What was asked of a [`FakeControl`].
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    /// [`MeshControl::close_peer`].
    ClosePeer(PeerKey, Code),
    /// [`MeshControl::readmit`].
    Readmit,
    /// [`MeshControl::set_join`].
    SetJoin(bool),
    /// [`MeshControl::set_relays`].
    SetRelays(Vec<RelaySpec>),
    /// [`MeshControl::note`].
    Note(Option<PeerKey>, Note),
    /// [`MeshControl::terminal_attached`].
    TerminalAttached(bool),
    /// [`MeshControl::network_changed`].
    NetworkChanged,
    /// [`MeshControl::bye`].
    Bye(Bye),
    /// [`MeshControl::shutdown`].
    Shutdown,
}

/// Answers as an endpoint without a connection would, and keeps what it was asked. Streams it opens
/// through the dialer it was given, which finds a key under its hex digits as the name of a machine.
pub struct FakeControl {
    key: PeerKey,
    dialer: Arc<dyn Dialer>,
    asked: Mutex<Vec<Asked>>,
    links: Mutex<Vec<LinkStatus>>,
}

impl FakeControl {
    /// The control of a machine with this key.
    pub fn new(key: PeerKey, dialer: Arc<dyn Dialer>) -> FakeControl {
        FakeControl {
            key,
            dialer,
            asked: Mutex::default(),
            links: Mutex::default(),
        }
    }

    /// Everything it was asked so far, in order.
    pub fn asked(&self) -> Vec<Asked> {
        lock(&self.asked).clone()
    }

    /// What [`MeshControl::status`] answers from now on.
    pub fn set_links(&self, links: Vec<LinkStatus>) {
        *lock(&self.links) = links;
    }

    fn keep(&self, asked: Asked) {
        lock(&self.asked).push(asked);
    }

    async fn open(&self, key: &PeerKey, kind: Kind, wait: Duration) -> Result<Opened, DialError> {
        let to = PeerRef {
            machine: key.to_string(),
            system: None,
        };
        self.dialer.open(&to, kind, wait).await
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MeshControl for FakeControl {
    fn key(&self) -> PeerKey {
        self.key
    }

    fn local_addrs(&self) -> Vec<String> {
        Vec::new()
    }

    fn bound(&self) -> Vec<SocketAddr> {
        Vec::new()
    }

    fn home_relay(&self) -> Option<String> {
        None
    }

    fn status(&self) -> Vec<LinkStatus> {
        lock(&self.links).clone()
    }

    fn close_peer(&self, key: &PeerKey, code: Code) {
        self.keep(Asked::ClosePeer(*key, code));
    }

    fn open_fresh<'a>(
        &'a self,
        key: &'a PeerKey,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        Box::pin(self.open(key, kind, wait))
    }

    fn dial_join<'a>(
        &'a self,
        key: &'a PeerKey,
        addrs: &'a [String],
        relays: &'a [RelaySpec],
        wait: Duration,
    ) -> BoxFuture<'a, Result<(StreamIo, [u8; 32]), DialError>> {
        let _ = (addrs, relays);
        Box::pin(async move {
            // Joining has no kind byte on the wire; the dialer needs one to be asked at all.
            let opened = self.open(key, Kind::Peers, wait).await?;
            Ok((opened.io, opened.binding))
        })
    }

    fn readmit(&self) {
        self.keep(Asked::Readmit);
    }

    fn set_join(&self, open: bool) {
        self.keep(Asked::SetJoin(open));
    }

    fn set_relays(&self, relays: Vec<RelaySpec>) {
        self.keep(Asked::SetRelays(relays));
    }

    fn note(&self, key: Option<&PeerKey>, note: Note) {
        self.keep(Asked::Note(key.copied(), note));
    }

    fn terminal_attached(&self, now: bool) {
        self.keep(Asked::TerminalAttached(now));
    }

    fn network_changed(&self) -> BoxFuture<'_, ()> {
        self.keep(Asked::NetworkChanged);
        Box::pin(std::future::ready(()))
    }

    fn bye(&self, why: Bye, grace: Duration) -> BoxFuture<'_, ()> {
        let _ = grace;
        self.keep(Asked::Bye(why));
        Box::pin(std::future::ready(()))
    }

    fn shutdown(&self, grace: Duration) -> BoxFuture<'_, ()> {
        let _ = grace;
        self.keep(Asked::Shutdown);
        Box::pin(std::future::ready(()))
    }
}

#[cfg(test)]
mod tests {
    use legion_wire::PeerFacts;
    use legion_wire::control::ByeWhy;
    use legion_wire::testing::MemDialer;

    use super::*;

    #[tokio::test]
    async fn keeps_what_it_was_asked_and_opens_through_its_dialer() {
        let (own, far) = (PeerKey([1; 32]), PeerKey([2; 32]));
        let facts: PeerFacts = serde_json::from_value(serde_json::json!({
            "machine": "tower",
            "path": {"via": "direct"},
        }))
        .unwrap();
        let dialer = MemDialer::new(facts, |_, _| Box::pin(std::future::ready(())));
        let control = FakeControl::new(own, dialer.clone());
        assert_eq!(control.key(), own);

        let wait = Duration::from_secs(1);
        let opened = control.open_fresh(&far, Kind::Probe, wait).await.unwrap();
        assert_eq!(opened.facts.machine, "tower");
        let (_io, binding) = control.dial_join(&far, &[], &[], wait).await.unwrap();
        assert_eq!(binding, MemDialer::BINDING);
        assert_eq!(dialer.opened(), 2);
        dialer.refuse(Some(DialError::Busy));
        let refused = control.open_fresh(&far, Kind::Probe, wait).await;
        assert!(matches!(refused, Err(DialError::Busy)));

        let bye = Bye {
            why: ByeWhy::Update,
            back_ms: 3000,
        };
        control.close_peer(&far, Code::Removed);
        control.set_join(true);
        control.bye(bye.clone(), wait).await;
        assert_eq!(
            control.asked(),
            [
                Asked::ClosePeer(far, Code::Removed),
                Asked::SetJoin(true),
                Asked::Bye(bye),
            ]
        );
    }
}
