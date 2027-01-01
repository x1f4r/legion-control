//! What every part of the node shares.

use std::sync::Arc;

use jiff::Timestamp;
use legion_core::audit::{AuditPeer, Outcome};
use legion_core::config::{NodeFile, NodeName};
use legion_core::policy::Policy;
use legion_core::{CallPeer, CancellationToken, Node, Paths, PeerTrust, Pinned, Router};
use legion_mesh::{MeshControl, Peer};
use legion_wire::{Dialer, PeerKey, PeerRef};
use serde_json::Value;

use crate::{
    attach, children, confirm, devices, exchange, forwards, front, guests, join, lease, listen,
    local, pipes, proxy, udp,
};

/// The name of the system of a machine that names none, as in `fleet.toml`.
const ONLY_SYSTEM: &str = "default";

/// The node as its parts see it.
pub(crate) struct NodeCtx {
    /// The tools, the configuration and the audit log of this machine.
    pub node: Node,
    /// Where its files are.
    pub paths: Paths,
    /// Who the other machines are.
    pub book: Arc<dyn PeerTrust>,
    /// Runs calls here and on other machines.
    pub router: Arc<dyn Router>,
    /// Opens streams to other machines.
    pub dialer: Arc<dyn Dialer>,
    /// The endpoint.
    pub mesh: Arc<dyn MeshControl>,
    /// Ends streams whose right ends.
    pub leases: lease::Leases,
    /// Cancelled when the node ends.
    pub drain: CancellationToken,
    /// Calls and transfers.
    pub children: children::Children,
    /// Terminals and programs.
    pub holders: attach::Holders,
    /// The far halves of pipes.
    pub pipes: pipes::Pipes,
    /// What listens here for others.
    pub listens: listen::Listens,
    /// The forwards of this machine.
    pub forwards: forwards::Forwards,
    /// Those for UDP.
    pub udp: udp::Udp,
    /// The proxy for programs that take one.
    pub proxy: proxy::Proxy,
    /// Web services by name.
    pub front: front::Front,
    /// The list of machines, as the others have it.
    pub exchange: exchange::Exchange,
    /// Invites that are open.
    pub invites: join::Invites,
    /// Whether an update has shown that it works.
    pub confirm: confirm::Confirm,
    /// The door for guests.
    pub guests: guests::Guests,
    /// Paired phones.
    pub devices: devices::Devices,
    /// The programs of this machine.
    pub local: local::Local,
}

impl NodeCtx {
    /// A node with every part at rest.
    pub(crate) fn new(
        node: Node,
        book: Arc<dyn PeerTrust>,
        router: Arc<dyn Router>,
        dialer: Arc<dyn Dialer>,
        mesh: Arc<dyn MeshControl>,
    ) -> NodeCtx {
        let paths = node.paths().clone();
        NodeCtx {
            leases: lease::Leases::new(&paths),
            drain: CancellationToken::new(),
            children: children::Children::new(&paths),
            holders: attach::Holders::new(&paths),
            pipes: pipes::Pipes::new(&paths),
            listens: listen::Listens::new(&paths),
            forwards: forwards::Forwards::new(&paths),
            udp: udp::Udp::new(&paths),
            proxy: proxy::Proxy::new(&paths),
            front: front::Front::new(&paths),
            exchange: exchange::Exchange::new(&paths),
            invites: join::Invites::new(&paths),
            confirm: confirm::Confirm::new(&paths),
            guests: guests::Guests::new(&paths),
            devices: devices::Devices::new(&paths),
            local: local::Local::new(&paths),
            node,
            paths,
            book,
            router,
            dialer,
            mesh,
        }
    }

    /// Who comes with this key: a machine of the list, or a paired device. Guests have a door of
    /// their own and are not found here.
    pub(crate) fn who(&self, key: &PeerKey) -> Option<Arc<Pinned>> {
        self.book
            .pin(key)
            .or_else(|| self.devices.pin(key))
            .map(Arc::new)
    }

    /// Whether somebody who was let in still has the right he had then, asked of whoever keeps it.
    /// A program of this machine has it as long as it runs.
    pub(crate) fn still(&self, who: &Pinned) -> bool {
        if who.local().is_some() {
            true
        } else if who.guest().is_some() {
            legion_core::guests::Guests::load(self.node.config())
                .is_ok_and(|guests| guests.still(who, Timestamp::now()))
        } else if who.device().is_some() {
            self.devices.still(who)
        } else {
            self.book.still(who)
        }
    }

    /// Whether `to` is the system that runs on this machine now, to which no connection leads.
    pub(crate) fn is_me(&self, to: &PeerRef) -> bool {
        if to.machine != self.node.name() {
            return false;
        }
        let Some(asked) = &to.system else {
            return true;
        };
        let file = self.node.config().get::<NodeFile>().ok();
        let here = file
            .and_then(|file| file.system.as_ref().map(NodeName::to_string))
            .unwrap_or_else(|| ONLY_SYSTEM.to_owned());
        *asked == here
    }

    /// The policy, or one with the owner alone while the file is damaged, so that the owner can
    /// still reach this machine to repair it. Every peer comes with the principal its key has here,
    /// so nobody becomes the owner by that.
    pub(crate) fn policy(&self) -> Arc<Policy> {
        Policy::load_or_owner_only(self.node.config()).0
    }

    /// Writes down something that happened on the mesh: see [`legion_core::audit::AuditLog::event`].
    pub(crate) async fn audit(
        &self,
        tool: &'static str,
        peer: Option<&Peer>,
        principal: Option<&str>,
        outcome: Outcome,
        args: Value,
    ) {
        let node = self.node.clone();
        let peer = peer.map(|peer| AuditPeer::from(&call_peer(peer)));
        let principal = principal.map(str::to_owned);
        // The log is locked between processes, so writing it can take a moment. A panic in it has
        // been reported where it happened.
        let _ = tokio::task::spawn_blocking(move || {
            node.audit_log()
                .event(tool, peer, principal.as_deref(), outcome, args);
        })
        .await;
    }
}

/// The peer as a call names it.
pub(crate) fn call_peer(peer: &Peer) -> CallPeer {
    CallPeer {
        name: peer.name.clone(),
        key: peer.key,
        conn: peer.conn,
    }
}

#[cfg(test)]
pub(crate) use testing::nowhere;

#[cfg(test)]
mod testing {
    use std::time::Duration;

    use legion_core::peers::testing::MemoryTrust;
    use legion_core::{Local, Registry};
    use legion_mesh::testing::FakeControl;
    use legion_wire::{BoxFuture, DialError, Kind, Opened, PathInfo};

    use super::*;

    /// A dialler for a part that opens no stream: it reaches nobody.
    pub(crate) fn nowhere() -> Arc<dyn Dialer> {
        struct Nowhere;
        impl Dialer for Nowhere {
            fn open<'a>(
                &'a self,
                _: &'a PeerRef,
                _: Kind,
                _: Duration,
            ) -> BoxFuture<'a, Result<Opened, DialError>> {
                Box::pin(std::future::ready(Err(DialError::NoKey)))
            }

            fn path<'a>(&'a self, _: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
                Box::pin(std::future::ready(None))
            }
        }
        Arc::new(Nowhere)
    }

    impl NodeCtx {
        /// A node without a network for the tests of one part: every other part is there as it is,
        /// and no other machine is known.
        pub(crate) fn testing(paths: Paths, dialer: Arc<dyn Dialer>) -> Arc<NodeCtx> {
            NodeCtx::testing_with(paths, dialer, Arc::new(MemoryTrust::new()))
        }

        /// The same with a list of machines the test keeps.
        pub(crate) fn testing_with(
            paths: Paths,
            dialer: Arc<dyn Dialer>,
            book: Arc<MemoryTrust>,
        ) -> Arc<NodeCtx> {
            let key = PeerKey::from_seed(&[0x11; 32]);
            let mesh = Arc::new(FakeControl::new(key, dialer.clone()));
            let node = Node::new(paths, Registry::new());
            Arc::new(NodeCtx::new(node, book, Arc::new(Local), dialer, mesh))
        }
    }
}

#[cfg(test)]
mod tests {
    use legion_core::peers::testing::MemoryTrust;
    use legion_core::policy::Principal;
    use serde_json::json;

    use super::*;

    fn to(machine: &str, system: Option<&str>) -> PeerRef {
        PeerRef {
            machine: machine.to_owned(),
            system: system.map(str::to_owned),
        }
    }

    #[test]
    fn a_right_ends_where_it_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let trust = Arc::new(MemoryTrust::new());
        let ctx = NodeCtx::testing_with(Paths::under(home.path()), nowhere(), trust.clone());
        let key = PeerKey([7; 32]);
        assert!(ctx.who(&key).is_none());

        trust.set(key, "tower", Principal::parse("operator").unwrap());
        let who = ctx.who(&key).unwrap();
        assert_eq!((who.name(), who.principal()), ("tower", "operator"));
        assert!(ctx.still(&who));
        trust.remove(&key);
        assert!(!ctx.still(&who) && ctx.who(&key).is_none());

        // A program of this machine is asked of nobody, and a device of the list of devices.
        assert!(ctx.still(&Pinned::from_local(key, "pi", false)));
        let owner = Principal::parse("owner").unwrap();
        trust.set(key, "phone", owner.clone());
        assert!(!ctx.still(&Pinned::from_device("phone", "0011", owner, key)));
    }

    #[test]
    fn only_the_system_that_runs_here_is_this_machine() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let config = ctx.paths.config_dir().to_owned();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("node.toml"), "name = \"tower\"\n").unwrap();
        assert!(ctx.is_me(&to("tower", None)) && ctx.is_me(&to("tower", Some("default"))));
        assert!(!ctx.is_me(&to("tower", Some("windows"))) && !ctx.is_me(&to("pi", None)));

        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let config = ctx.paths.config_dir().to_owned();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("node.toml"),
            "name = \"tower\"\nsystem = \"linux\"\n",
        )
        .unwrap();
        assert!(ctx.is_me(&to("tower", None)) && ctx.is_me(&to("tower", Some("linux"))));
        assert!(!ctx.is_me(&to("tower", Some("windows"))));
    }

    #[tokio::test]
    async fn what_happens_is_written_down() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let peer = Peer {
            key: PeerKey([0xab; 32]),
            name: "tower".to_owned(),
            conn: 7,
            gone: CancellationToken::new(),
            binding: [0; 32],
            datagrams: None,
        };
        ctx.audit(
            "mesh.connect",
            Some(&peer),
            Some("owner"),
            Outcome::Ok,
            json!({"path": "direct"}),
        )
        .await;
        let text = std::fs::read_to_string(ctx.node.audit_log().path()).unwrap();
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(line["tool"], "mesh.connect");
        assert_eq!(
            line["peer"],
            json!({"name": "tower", "key": "ababababab", "conn": 7})
        );
    }
}
