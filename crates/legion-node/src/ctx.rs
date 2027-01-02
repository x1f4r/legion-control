//! What every part of the node shares.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jiff::Timestamp;
use legion_core::audit::{AuditPeer, Outcome};
use legion_core::config::{NodeFile, NodeName};
use legion_core::policy::Policy;
use legion_core::reach::Reach;
use legion_core::{CallPeer, CancellationToken, Node, Paths, PeerBook, Pinned, Router};
use legion_mesh::{MeshControl, Peer};
use legion_wire::{Dialer, PeerKey, PeerRef};
use serde_json::{Value, json};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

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
    pub book: PeerBook,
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
    /// Counts the lines of the audit log that are still to come: see [`NodeCtx::audited`].
    lines: TaskTracker,
}

impl NodeCtx {
    /// A node with every part at rest.
    pub(crate) fn new(
        node: Node,
        book: PeerBook,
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
            lines: TaskTracker::new(),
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
        } else if let Some(guest) = who.guest() {
            // What a stolen machine or phone has made ends with it.
            if self.book.stolen(&guest.by) {
                return false;
            }
            // His right ends also with the service, so both files count. One that cannot be read
            // gives nobody a right.
            let config = self.node.config();
            match (
                legion_core::guests::Guests::load(config),
                Reach::load(config),
            ) {
                (Ok(guests), Ok(reach)) => guests.still(who, &reach, Timestamp::now()),
                _ => false,
            }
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
        let line = self.line(tool, peer, principal, outcome, args);
        // The log is locked between processes, so writing it can take a moment. A panic in it has
        // been reported where it happened.
        let _ = tokio::task::spawn_blocking(move || drop(line)).await;
    }

    /// Writes down that something began, such as `term.open`, and gives what writes down its end, as
    /// `close`, when it is dropped.
    pub(crate) async fn audit_open(
        &self,
        open: &'static str,
        close: &'static str,
        peer: Option<&Peer>,
        principal: Option<&str>,
        args: Value,
    ) -> AuditSpan {
        // Made first: a task that is cancelled while the first line is written leaves both.
        let span = AuditSpan {
            line: Some(self.line(close, peer, principal, Outcome::Ok, args.clone())),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            end: OnceLock::new(),
        };
        self.audit(open, peer, principal, Outcome::Ok, args).await;
        span
    }

    /// Waits until every line of the audit log is written, also the closing ones of what is still
    /// open, but not longer than `grace`.
    ///
    /// The last thing a node does, when its parts have ended and its connections are closed: the
    /// process ends as soon as [`crate::run()`] comes back, and nobody writes a line after that.
    pub(crate) async fn audited(&self, grace: Duration) {
        self.lines.close();
        let all = tokio::time::timeout(grace, self.lines.wait()).await;
        if all.is_err() {
            let missing = self.lines.len();
            let _ = writeln!(
                std::io::stderr(),
                "legion: the node ends without the last lines of its audit log ({missing} missing)"
            );
        }
    }

    fn line(
        &self,
        tool: &'static str,
        peer: Option<&Peer>,
        principal: Option<&str>,
        outcome: Outcome,
        args: Value,
    ) -> Line {
        Line {
            node: self.node.clone(),
            tool,
            peer: peer.map(|peer| AuditPeer::from(&call_peer(peer))),
            principal: principal.map(str::to_owned),
            outcome,
            args,
            _counted: self.lines.token(),
        }
    }
}

/// A line of the audit log that is still to come. It is written when this is dropped and in no
/// other way, so it is there also if the runtime ends and throws away the work that had it.
struct Line {
    node: Node,
    tool: &'static str,
    peer: Option<AuditPeer>,
    principal: Option<String>,
    outcome: Outcome,
    args: Value,
    /// Given back after the line was written, because fields are dropped last.
    _counted: TaskTrackerToken,
}

impl Drop for Line {
    fn drop(&mut self) {
        let (peer, args) = (self.peer.take(), self.args.take());
        let log = self.node.audit_log();
        log.event(
            self.tool,
            peer,
            self.principal.as_deref(),
            self.outcome,
            args,
        );
    }
}

/// Something that was written down when it began. The line about its end comes when this is dropped,
/// so also for a stream that was cut and a task that was cancelled, and at the end of the node if
/// that waits for [`NodeCtx::audited`].
pub(crate) struct AuditSpan {
    /// There until this is dropped.
    line: Option<Line>,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    end: OnceLock<(Outcome, String)>,
}

impl AuditSpan {
    /// Counts what came from the peer and what went to it.
    pub(crate) fn moved(&self, from_peer: u64, to_peer: u64) {
        self.bytes_in.fetch_add(from_peer, Ordering::Relaxed);
        self.bytes_out.fetch_add(to_peer, Ordering::Relaxed);
    }

    /// Says how it ended. Only the first time counts, and without it the line says that it was cut.
    pub(crate) fn end(&self, outcome: Outcome, reason: &str) {
        let _ = self.end.set((outcome, reason.to_owned()));
    }
}

impl Drop for AuditSpan {
    fn drop(&mut self) {
        let Some(mut line) = self.line.take() else {
            return;
        };
        let (outcome, reason) = self
            .end
            .take()
            .unwrap_or_else(|| (Outcome::Ok, "cut".to_owned()));
        line.outcome = outcome;
        if let Value::Object(args) = &mut line.args {
            args.insert("in".to_owned(), json!(*self.bytes_in.get_mut()));
            args.insert("out".to_owned(), json!(*self.bytes_out.get_mut()));
            args.insert("reason".to_owned(), json!(reason));
        }
        // As in `audit`, but without anybody who waits for it here.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(move || drop(line))),
            Err(_) => drop(line),
        }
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
            let book = PeerBook::in_memory(book);
            Arc::new(NodeCtx::new(node, book, Arc::new(Local), dialer, mesh))
        }
    }
}

#[cfg(test)]
mod tests {
    use legion_core::guests::{Guest, GuestRight, Guests};
    use legion_core::peers::testing::MemoryTrust;
    use legion_core::policy::Principal;
    use legion_core::testing::TestFleet;
    use legion_core::{Local, Registry};
    use legion_mesh::testing::FakeControl;
    use legion_wire::peers::Block;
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

    /// A guest whom a thief has let in goes with him, also if the entry is still in the file.
    #[test]
    fn the_right_of_a_guest_ends_with_whoever_gave_it() {
        let fleet = TestFleet::new(&["tower", "pi"]);
        let paths = fleet.paths("tower");
        let (key, pi) = (fleet.key("tower"), fleet.key("pi"));
        let (book, dialer) = (PeerBook::open(&paths), nowhere());
        let mesh = Arc::new(FakeControl::new(key, dialer.clone()));
        let node = Node::new(paths, Registry::new());
        let ctx = NodeCtx::new(node, book.clone(), Arc::new(Local), dialer, mesh);

        let (now, config) = (Timestamp::now(), ctx.node.config());
        let hour = now + jiff::SignedDuration::from_hours(1);
        let seed = PeerKey([0xa0; 32]);
        Guests::edit(config, &book, |guests| {
            let guest = Guest {
                name: "anna".to_owned(),
                key: None,
                seed_key: seed,
                invite_until: hour,
                right: GuestRight::Term {
                    id: "t1".to_owned(),
                    mode: legion_wire::hold::Mode::Watch,
                },
                relay: "https://relay.example".to_owned(),
                until: hour,
                by: vec![pi],
                offered: None,
            };
            guests.invite(guest, now)
        })
        .unwrap();
        let anna = Guests::load(config).unwrap().by_seed(&seed, now).unwrap();
        let anna = Pinned::from_guest(&anna);
        assert!(ctx.still(&anna));
        book.block(Block {
            key: pi,
            pairing: None,
            name: "pi".to_owned(),
            at: now.to_string(),
            by: Vec::new(),
            stolen: true,
            signed: false,
            ssh: Vec::new(),
        })
        .unwrap();
        assert!(!ctx.still(&anna));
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

    #[tokio::test]
    async fn the_end_is_written_down_though_nobody_says_it() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let lines = || -> Vec<Value> {
            let text = std::fs::read_to_string(ctx.node.audit_log().path()).unwrap();
            let lines = text.lines();
            lines
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let args = json!({"program": "bash"});
        let open = ctx.audit_open("term.open", "term.close", None, Some("owner"), args.clone());
        let span = open.await;
        assert_eq!(lines().len(), 1, "the end was written before it came");

        // A task that is cancelled says nothing, and still leaves its line.
        let task = tokio::spawn(async move {
            span.moved(3, 70_000);
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        while lines().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let said = &lines()[1];
        assert_eq!(
            (&said["tool"], &said["principal"]),
            (&json!("term.close"), &json!("owner"))
        );
        let text = said["args"].to_string();
        assert!(
            text.contains("70000") && text.contains("bash") && text.contains("cut"),
            "{text}"
        );

        // One that knows how it ended says that, and only the first word counts.
        let span = ctx
            .audit_open("pipe.open", "pipe.close", None, None, args)
            .await;
        span.end(
            Outcome::Error(legion_proto::ErrorCode::Denied),
            "the right ended",
        );
        span.end(Outcome::Ok, "cut");
        drop(span);
        while lines().len() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let said = &lines()[3];
        assert_eq!(said["outcome"], "denied");
        assert!(said["args"].to_string().contains("the right ended"));
    }

    /// What the log of this machine holds now, without waiting for anything.
    fn written(ctx: &NodeCtx, tool: &str) -> usize {
        let text = std::fs::read_to_string(ctx.node.audit_log().path()).unwrap();
        let lines = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        lines.filter(|line| line["tool"] == tool).count()
    }

    async fn open(ctx: &NodeCtx) -> AuditSpan {
        ctx.audit_open("term.open", "term.close", None, None, json!({}))
            .await
    }

    /// Time enough for a machine that is busy with other tests.
    const LONG: Duration = Duration::from_secs(60);

    /// As many threads as a small machine gives the node.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_runtime_that_ends_throws_no_line_away() {
        for patient in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
            let runtime = runtime();
            runtime.block_on(async {
                for _ in 0..5 {
                    let span = open(&ctx).await;
                    tokio::spawn(async move {
                        span.moved(1, 1);
                        std::future::pending::<()>().await;
                    });
                }
            });
            if patient {
                runtime.shutdown_timeout(LONG);
            } else {
                drop(runtime);
            }
            assert_eq!(
                (written(&ctx, "term.open"), written(&ctx, "term.close")),
                (5, 5)
            );
        }
    }

    #[test]
    fn a_node_that_ends_waits_for_its_last_lines() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let runtime = runtime();
        runtime.block_on(async {
            let wait = Duration::from_millis(50);
            // Another program has the log, so the line cannot be written for now.
            let span = open(&ctx).await;
            let other = std::fs::File::options()
                .write(true)
                .open(ctx.paths.audit_lock())
                .unwrap();
            other.lock().unwrap();
            drop(span);
            let early = tokio::time::timeout(wait, ctx.audited(LONG)).await;
            assert!(early.is_err(), "the node did not wait for the log");
            other.unlock().unwrap();
            ctx.audited(LONG).await;
            assert_eq!(written(&ctx, "term.close"), 1);

            // And one whose line comes only when its stream was cut.
            let span = open(&ctx).await;
            let task = tokio::spawn(async move {
                let _span = span;
                std::future::pending::<()>().await;
            });
            let early = tokio::time::timeout(wait, ctx.audited(LONG)).await;
            assert!(early.is_err(), "the node did not wait for what is open");
            task.abort();
            ctx.audited(LONG).await;
        });
        // As the program does it: whatever is not written by now never will be.
        runtime.shutdown_background();
        assert_eq!(written(&ctx, "term.close"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn what_never_ends_does_not_keep_the_node() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let span = open(&ctx).await;
        let start = tokio::time::Instant::now();
        ctx.audited(LONG).await;
        assert!(start.elapsed() >= LONG && start.elapsed() < 2 * LONG);
        assert_eq!(written(&ctx, "term.close"), 0);
        drop(span);
        ctx.audited(LONG).await;
        assert_eq!(written(&ctx, "term.close"), 1);
    }
}
