//! Running a node from its start to its end.

use std::process::ExitCode;
use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::not_yet;

// A running node has the doors and the way to the other machines. Named already, so that every build
// shows whether it can be made for that system.
use legion_doors as _;
use legion_net as _;

use crate::ctx::NodeCtx;
use crate::{
    attach, children, confirm, devices, exchange, forwards, front, guests, join, listen, local,
    pipes, proxy, self_test, udp,
};

/// How a node is to run.
#[derive(Clone, Debug)]
pub struct NodeOptions {
    /// Whose node it is: its configuration, its state and its program.
    pub paths: Paths,
    /// Started by the guard, so it reports to it and ends when it does.
    pub under_guard: bool,
    /// Only show that this program can run a node at all: a key of its own, no port that anybody
    /// else reaches, one call to itself, and the end.
    pub self_test: bool,
}

/// Runs a node until it is told to end. The exit code tells the guard whether to start another.
pub async fn run(options: NodeOptions) -> Result<ExitCode, ErrorBody> {
    if options.self_test {
        return self_test::run(&options.paths).await;
    }
    Err(not_yet("run a node"))
}

/// What every part does in the background. Comes back when all of them have ended, which they do
/// with [`NodeCtx::drain`]. Then the connections are closed, and the last thing before [`run`]
/// comes back is [`NodeCtx::audited`].
pub(crate) async fn parts(ctx: Arc<NodeCtx>) {
    tokio::join!(
        attach::Holders::run(ctx.clone()),
        children::Children::run(ctx.clone()),
        confirm::Confirm::run(ctx.clone()),
        devices::Devices::run(ctx.clone()),
        exchange::Exchange::run(ctx.clone()),
        forwards::Forwards::run(ctx.clone()),
        front::Front::run(ctx.clone()),
        guests::Guests::run(ctx.clone()),
        join::Invites::run(ctx.clone()),
        listen::Listens::run(ctx.clone()),
        local::Local::run(ctx.clone()),
        pipes::Pipes::run(ctx.clone()),
        proxy::Proxy::run(ctx.clone()),
        udp::Udp::run(ctx),
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn every_part_ends_with_the_node() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), crate::ctx::nowhere());
        let parts = tokio::spawn(parts(ctx.clone()));
        ctx.drain.cancel();
        tokio::time::timeout(Duration::from_secs(10), parts)
            .await
            .expect("a part went on")
            .unwrap();
    }

    #[tokio::test]
    async fn a_node_says_that_it_cannot_run_yet() {
        let home = tempfile::tempdir().unwrap();
        for self_test in [false, true] {
            let options = NodeOptions {
                paths: Paths::under(home.path()),
                under_guard: false,
                self_test,
            };
            let error = run(options).await.unwrap_err();
            assert_eq!(error.code, legion_proto::ErrorCode::Unsupported);
        }
        // And it leaves nothing behind, neither a key nor a socket.
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }
}
