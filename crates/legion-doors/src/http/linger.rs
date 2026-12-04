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
use tokio_util::sync::CancellationToken;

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
                    match Arc::clone(&this.budget).try_acquire_owned() {
                        Ok(place) if !this.closing.is_cancelled() => {
                            this.slot = None;
                            this.state = State::Draining {
                                _place: place,
                                deadline: Box::pin(tokio::time::sleep(LINGER)),
                                left: LINGER_BYTES,
                            };
                        }
                        _ => this.state = State::Closed,
                    }
                }
                State::Draining { deadline, left, .. } => {
                    if this.closing.is_cancelled() || deadline.as_mut().poll(cx).is_ready() {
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
