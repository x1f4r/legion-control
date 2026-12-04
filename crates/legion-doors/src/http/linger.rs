//! Closing a connection without resetting it on what the client still sends.
//!
//! A reply sent before its request's body is read, as a refusal is, leaves that body unread when
//! the connection closes, and closing a socket on unread bytes resets it. Windows then discards
//! the reply before the client reads it. So the shutdown hyper asks for once it has flushed the
//! last response shuts the write side, and then reads and drops what the client still sends,
//! within a time and a byte budget, before the socket closes.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// How long a closing connection goes on reading what the client still sends.
pub(crate) const LINGER: Duration = Duration::from_secs(2);

/// How many bytes a closing connection reads before it gives up and closes anyway.
pub(crate) const LINGER_BYTES: usize = super::MAX_BODY;

/// How many connections linger at once. Past this, a closing connection closes straight away.
pub(crate) const MAX_LINGERING: usize = 32;

/// A connection's socket, which lingers when it is shut down.
pub(crate) struct Lingering<S> {
    inner: S,
    /// The connection's place among those served at once, given back as soon as it lingers.
    slot: Option<OwnedSemaphorePermit>,
    budget: Arc<Semaphore>,
    closing: CancellationToken,
    state: State,
}

enum State {
    Open,
    Draining {
        _place: OwnedSemaphorePermit,
        deadline: Pin<Box<Sleep>>,
        /// Wakes the drain when the server stops, so it does not wait out `LINGER`.
        stopped: Pin<Box<WaitForCancellationFutureOwned>>,
        left: usize,
    },
    Closed,
}

impl<S> Lingering<S> {
    /// `slot` is released once the connection lingers, `budget` bounds how many linger, and
    /// `closing` cuts lingering short when the server stops.
    pub(crate) fn new(
        inner: S,
        slot: Option<OwnedSemaphorePermit>,
        budget: Arc<Semaphore>,
        closing: CancellationToken,
    ) -> Lingering<S> {
        Lingering {
            inner,
            slot,
            budget,
            closing,
            state: State::Open,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Lingering<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Lingering<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Hyper calls this only once everything it had to write is flushed.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            match &mut this.state {
                State::Open => {
                    if let Err(error) = ready!(Pin::new(&mut this.inner).poll_shutdown(cx)) {
                        this.state = State::Closed;
                        return Poll::Ready(Err(error));
                    }
                    if this.closing.is_cancelled() {
                        this.state = State::Closed;
                        continue;
                    }
                    match Arc::clone(&this.budget).try_acquire_owned() {
                        Ok(place) => {
                            this.slot = None;
                            this.state = State::Draining {
                                _place: place,
                                deadline: Box::pin(tokio::time::sleep(LINGER)),
                                stopped: Box::pin(this.closing.clone().cancelled_owned()),
                                left: LINGER_BYTES,
                            };
                        }
                        Err(_) => this.state = State::Closed,
                    }
                }
                State::Draining {
                    deadline,
                    stopped,
                    left,
                    ..
                } => {
                    if stopped.as_mut().poll(cx).is_ready() || deadline.as_mut().poll(cx).is_ready()
                    {
                        this.state = State::Closed;
                        continue;
                    }
                    let mut sink = [0; 4096];
                    let mut buf = ReadBuf::new(&mut sink);
                    match Pin::new(&mut this.inner).poll_read(cx, &mut buf) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(())) if !buf.filled().is_empty() => {
                            *left = left.saturating_sub(buf.filled().len());
                            if *left == 0 {
                                this.state = State::Closed;
                            }
                        }
                        // The client has closed its side, or is gone.
                        Poll::Ready(_) => this.state = State::Closed,
                    }
                }
                State::Closed => return Poll::Ready(Ok(())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;

    /// A server side that holds the one slot of `slots`, lingering within `budget`, and the
    /// client side that has already sent `sent` bytes the server never read.
    async fn pair(
        slots: &Arc<Semaphore>,
        budget: usize,
        sent: usize,
    ) -> (Lingering<DuplexStream>, DuplexStream, CancellationToken) {
        let (mut client, server) = duplex(64 * 1024);
        client.write_all(&vec![b' '; sent]).await.unwrap();
        let slot = Arc::clone(slots).try_acquire_owned().unwrap();
        let closing = CancellationToken::new();
        let server = Lingering::new(
            server,
            Some(slot),
            Arc::new(Semaphore::new(budget)),
            closing.clone(),
        );
        (server, client, closing)
    }

    #[tokio::test]
    async fn lingers_until_the_client_closes_and_gives_its_slot_back() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, mut client, _) = pair(&slots, 1, 10_000).await;
        let lingering = tokio::spawn(async move { server.shutdown().await });
        // The client still sees the end of what the server wrote, as a close.
        assert_eq!(client.read(&mut [0; 16]).await.unwrap(), 0);
        // Lingering has handed the slot back and goes on reading what the client sends.
        let _slot = Arc::clone(&slots).acquire_owned().await.unwrap();
        client.write_all(&[b' '; 1000]).await.unwrap();
        assert!(!lingering.is_finished());
        drop(client);
        lingering.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn closes_at_once_past_the_budget() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, _client, _) = pair(&slots, 0, 10_000).await;
        server.shutdown().await.unwrap();
        assert_eq!(slots.available_permits(), 0);
        drop(server);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn closes_at_once_when_the_server_stops() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, _client, closing) = pair(&slots, 1, 10_000).await;
        closing.cancel();
        server.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stops_lingering_when_the_server_stops_mid_drain() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, _client, closing) = pair(&slots, 1, 10_000).await;
        let started = tokio::time::Instant::now();
        let lingering = tokio::spawn(async move { server.shutdown().await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!lingering.is_finished());
        closing.cancel();
        lingering.await.unwrap().unwrap();
        assert!(started.elapsed() < LINGER);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_client_that_neither_sends_nor_closes() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, _client, _) = pair(&slots, 1, 10_000).await;
        let started = tokio::time::Instant::now();
        server.shutdown().await.unwrap();
        assert_eq!(started.elapsed(), LINGER);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_client_that_never_stops_sending() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut server, mut client, _) = pair(&slots, 1, 0).await;
        let sending = tokio::spawn(async move {
            let piece = [b' '; 8192];
            while client.write_all(&piece).await.is_ok() {}
        });
        let started = tokio::time::Instant::now();
        server.shutdown().await.unwrap();
        // The client kept the runtime busy, so paused time never moved: the byte budget ended it.
        assert!(started.elapsed() < LINGER);
        drop(server);
        sending.await.unwrap();
    }
}
