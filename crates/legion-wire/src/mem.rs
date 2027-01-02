//! One direction of a stream in memory, which ends the way a QUIC stream does: cleanly only if its
//! writer shut it down, and with a code otherwise.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::{Instant, Sleep, sleep_until};

use crate::BoxFuture;
use crate::code::Ended;
use crate::dial::ResetCode;

/// How long a shutdown waits for the other side to have everything.
pub(crate) const LAST_WAIT: Duration = Duration::from_secs(3);

/// How long bytes are under way. Shared, so that a test can change it while streams run.
#[derive(Clone, Debug, Default)]
pub(crate) struct Delay(Arc<AtomicU64>);

impl Delay {
    #[cfg(feature = "testing")]
    pub(crate) fn set(&self, one_way: Duration) {
        let micros = u64::try_from(one_way.as_micros()).unwrap_or(u64::MAX);
        self.0.store(micros, Ordering::Relaxed);
    }

    /// When something that leaves now arrives. `None` is at once.
    fn arrival(&self) -> Option<Instant> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            micros => Some(Instant::now() + Duration::from_micros(micros)),
        }
    }
}

struct State {
    /// What is under way or arrived, each part with the time at which it arrives.
    parts: VecDeque<(Option<Instant>, Bytes)>,
    len: usize,
    room: usize,
    /// The writer shut down, and when the reader learns it.
    finished: Option<Option<Instant>>,
    /// The writer or the connection is gone.
    broken: Option<Ended>,
    /// The reader is gone.
    stopped: Option<Ended>,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

impl State {
    fn wake(&mut self) {
        for waker in [self.reader.take(), self.writer.take()]
            .into_iter()
            .flatten()
        {
            waker.wake();
        }
    }
}

pub(crate) struct Shared {
    state: Mutex<State>,
    /// Told whenever `broken` or `stopped` is set.
    ended: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends this direction from outside, at both of its ends.
    pub(crate) fn break_off(&self, ended: Ended) {
        let mut state = self.state();
        // What had arrived before the connection went away can still be read; the reset of a stream
        // takes that with it.
        if !ended.whole_connection {
            state.parts.clear();
            state.len = 0;
            state.finished = None;
        }
        state.broken.get_or_insert(ended);
        state.wake();
        self.ended.notify_waiters();
    }
}

/// The writing end.
pub(crate) struct MemWrite {
    shared: Arc<Shared>,
    delay: Delay,
    reset_with: ResetCode,
    waiting: Option<Pin<Box<Sleep>>>,
}

/// The reading end.
pub(crate) struct MemRead {
    shared: Arc<Shared>,
    reset_with: ResetCode,
    waiting: Option<Pin<Box<Sleep>>>,
}

/// One direction that holds `room` bytes which nobody has read. Each end uses its own code when it
/// is dropped early.
pub(crate) fn pipe(
    room: usize,
    delay: Delay,
    writer: ResetCode,
    reader: ResetCode,
) -> (MemWrite, MemRead) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            parts: VecDeque::new(),
            len: 0,
            room: room.max(1),
            finished: None,
            broken: None,
            stopped: None,
            reader: None,
            writer: None,
        }),
        ended: Notify::new(),
    });
    (
        MemWrite {
            shared: Arc::clone(&shared),
            delay,
            reset_with: writer,
            waiting: None,
        },
        MemRead {
            shared,
            reset_with: reader,
            waiting: None,
        },
    )
}

/// Comes back once the other end of a stream broke off what `recv` reads or stopped what `send`
/// writes, or the connection is gone.
pub(crate) fn broken(recv: &MemRead, send: &MemWrite) -> BoxFuture<'static, Ended> {
    let (from, to) = (Arc::clone(&recv.shared), Arc::clone(&send.shared));
    Box::pin(async move {
        loop {
            // Each hears of everything from here on, before it is first asked.
            let (broke, stopped) = (from.ended.notified(), to.ended.notified());
            // Never both locked at once: the other end asks for them the other way round.
            let now = from.state().broken;
            let now = now.or_else(|| to.state().stopped);
            if let Some(ended) = now {
                return ended;
            }
            tokio::select! {
                () = broke => {}
                () = stopped => {}
            }
        }
    })
}

impl MemWrite {
    #[cfg(feature = "testing")]
    pub(crate) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }
}

impl AsyncWrite for MemWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = self.shared.state();
        if let Some(ended) = state.broken.or(state.stopped) {
            return Poll::Ready(Err(ended.into()));
        }
        if state.finished.is_some() {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        // A part without bytes would look like the end to the reader.
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let count = bytes.len().min(state.room - state.len);
        if count == 0 {
            state.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let part = Bytes::copy_from_slice(&bytes[..count]);
        state.parts.push_back((self.delay.arrival(), part));
        state.len += count;
        if let Some(reader) = state.reader.take() {
            reader.wake();
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        {
            let mut state = self.shared.state();
            if state.finished.is_some() && state.len == 0 {
                return Poll::Ready(Ok(()));
            }
            if let Some(ended) = state.broken.or(state.stopped) {
                return Poll::Ready(Err(ended.into()));
            }
            if state.finished.is_none() {
                state.finished = Some(self.delay.arrival());
                if let Some(reader) = state.reader.take() {
                    reader.wake();
                }
                if state.len == 0 {
                    return Poll::Ready(Ok(()));
                }
            }
            state.writer = Some(cx.waker().clone());
        }
        let until = self
            .waiting
            .get_or_insert_with(|| Box::pin(sleep_until(Instant::now() + LAST_WAIT)));
        until.as_mut().poll(cx).map(Ok)
    }
}

impl Drop for MemWrite {
    fn drop(&mut self) {
        let finished = self.shared.state().finished.is_some();
        if !finished {
            self.shared.break_off(Ended::stream(self.reset_with.get()));
        }
    }
}

impl AsyncRead for MemRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let arrives = {
                let mut state = self.shared.state();
                let arrives = match (state.parts.front(), state.finished) {
                    (Some((arrives, _)), _) => *arrives,
                    (None, Some(arrives)) => arrives,
                    (None, None) => {
                        if let Some(ended) = state.broken {
                            return Poll::Ready(Err(ended.into()));
                        }
                        state.reader = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                };
                let here = arrives.is_none_or(|arrives| arrives <= Instant::now());
                if here {
                    let Some((_, part)) = state.parts.front_mut() else {
                        return Poll::Ready(Ok(()));
                    };
                    let count = part.len().min(into.remaining());
                    into.put_slice(&part[..count]);
                    part.advance(count);
                    if part.is_empty() {
                        state.parts.pop_front();
                    }
                    state.len -= count;
                    if let Some(writer) = state.writer.take() {
                        writer.wake();
                    }
                    return Poll::Ready(Ok(()));
                }
                // What is still under way does not arrive any more.
                if let Some(ended) = state.broken {
                    return Poll::Ready(Err(ended.into()));
                }
                state.reader = Some(cx.waker().clone());
                arrives
            };
            if let Some(arrives) = arrives {
                let mut until = Box::pin(sleep_until(arrives));
                let passed = until.as_mut().poll(cx);
                self.waiting = Some(until);
                ready!(passed);
            }
        }
    }
}

impl Drop for MemRead {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        // A reader that has everything leaves nothing to stop.
        if state.finished.is_some() && state.len == 0 {
            return;
        }
        state.stopped = Some(Ended::stream(self.reset_with.get()));
        state.parts.clear();
        // The room is not given back: nothing is written here any more.
        state.wake();
        self.shared.ended.notify_waiters();
    }
}
