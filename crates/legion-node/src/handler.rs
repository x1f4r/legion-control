//! Gives every stream to the part that serves its kind, once it is clear who opened it.

use std::sync::{Arc, OnceLock, Weak};

use legion_core::policy::NOBODY;
use legion_core::{CancellationToken, Pinned};
use legion_mesh::{Peer, StreamHandler};
use legion_wire::{BoxFuture, Code, Kind, StreamIo};

use crate::ctx::NodeCtx;
use crate::{attach, children, confirm, exchange, join, listen, pipes, udp};

/// What the endpoint hands its streams to. The endpoint is made first and the node around it, so
/// this learns of the node only then.
#[derive(Default)]
pub(crate) struct NodeHandler(OnceLock<Weak<NodeCtx>>);

impl NodeHandler {
    /// Serves for this node from now on. Until then, every stream is turned away as one too many,
    /// which a caller takes as a reason to try again.
    pub(crate) fn serve_for(&self, ctx: &Arc<NodeCtx>) {
        // A second call names the same node: a process runs only one.
        let _ = self.0.set(Arc::downgrade(ctx));
    }

    fn ctx(&self) -> Option<Arc<NodeCtx>> {
        self.0.get()?.upgrade()
    }
}

impl StreamHandler for NodeHandler {
    fn serve(
        &self,
        peer: Arc<Peer>,
        kind: u8,
        io: StreamIo,
        gone: CancellationToken,
    ) -> BoxFuture<'static, Result<(), Code>> {
        let ctx = self.ctx();
        Box::pin(async move {
            let ctx = ctx.ok_or(Code::Busy)?;
            ctx.leases.refresh().await;
            match Kind::from_u8(kind) {
                // The key of an invitation is nobody. It may ask to be let in and nothing else.
                Some(Kind::Claim) if ctx.invites.knows(&peer.key) => {
                    return join::serve(ctx, peer, io, gone).await;
                }
                // These never wait, or two machines that were both away would wait for each other.
                Some(Kind::Peers | Kind::Probe) => {}
                // Our list may be old, and say more about this key than is true by now.
                _ => ctx.exchange.settled(&peer.key).await,
            }
            match ctx.who(&peer.key) {
                Some(who) => serve(ctx, who, peer, kind, io, gone).await,
                // Somebody we block could be right about us, so his list is looked at.
                None if kind == Kind::Peers as u8 && ctx.book.may_offer(&peer.key) => {
                    exchange::serve(ctx, None, peer, io, gone).await
                }
                None => Err(Code::Removed),
            }
        })
    }
}

/// Serves one stream for `who`, which is also the way of a program of this machine that asks its own
/// node for one.
pub(crate) async fn serve(
    ctx: Arc<NodeCtx>,
    who: Arc<Pinned>,
    peer: Arc<Peer>,
    kind: u8,
    io: StreamIo,
    gone: CancellationToken,
) -> Result<(), Code> {
    let kind = Kind::from_u8(kind).ok_or(Code::Unsupported)?;
    // A machine without any right still has to learn who was removed, and gets nothing else. Before
    // anything is started for it.
    if who.principal() == NOBODY && kind != Kind::Peers {
        return Err(Code::Unsupported);
    }
    match kind {
        Kind::Rpc | Kind::Xfer => children::serve(ctx, who, peer, kind, io, gone).await,
        Kind::Hold => attach::serve(ctx, who, peer, io, gone).await,
        Kind::Pipe => pipes::serve(ctx, who, peer, io, gone).await,
        Kind::Listen => listen::serve(ctx, who, peer, io, gone).await,
        Kind::Dgram => udp::serve(ctx, who, peer, io, gone).await,
        Kind::Peers => exchange::serve(ctx, Some(who), peer, io, gone).await,
        Kind::Probe => confirm::serve(ctx, who, peer, io, gone).await,
        // Whoever is known already has nothing to claim.
        Kind::Claim => Err(Code::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use legion_core::Paths;
    use legion_core::peers::testing::MemoryTrust;
    use legion_core::policy::Principal;
    use legion_wire::PeerKey;

    use super::*;
    use crate::ctx::nowhere;

    fn peer(key: PeerKey) -> Arc<Peer> {
        Arc::new(Peer {
            key,
            name: "tower".to_owned(),
            conn: 1,
            gone: CancellationToken::new(),
            binding: [0; 32],
            datagrams: None,
        })
    }

    #[tokio::test]
    async fn only_a_known_key_reaches_a_part() {
        let home = tempfile::tempdir().unwrap();
        let trust = Arc::new(MemoryTrust::new());
        let ctx = NodeCtx::testing_with(Paths::under(home.path()), nowhere(), trust.clone());
        let handler = NodeHandler::default();
        let key = PeerKey([7; 32]);
        let ask = |kind: u8| {
            let (io, _far) = StreamIo::pair(64);
            handler.serve(peer(key), kind, io, CancellationToken::new())
        };
        let rpc = Kind::Rpc as u8;
        assert_eq!(ask(rpc).await, Err(Code::Busy), "before the node is there");
        handler.serve_for(&ctx);
        assert_eq!(ask(rpc).await, Err(Code::Removed));

        // No part serves yet, and each says so; so does the handler for a kind of a later version.
        trust.set(key, "tower", Principal::parse("owner").unwrap());
        for kind in (0..=u8::MAX).filter(|kind| Kind::from_u8(*kind).is_some()) {
            assert_eq!(ask(kind).await, Err(Code::Unsupported), "{kind}");
        }
        assert_eq!(ask(0xee).await, Err(Code::Unsupported));

        // A node that has ended serves nothing more, though its endpoint may live on for a moment.
        drop(ctx);
        assert_eq!(ask(rpc).await, Err(Code::Busy));
    }
}
