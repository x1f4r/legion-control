//! The queue between whoever reads the frames of a stream and whoever writes to a local program.
//!
//! On a stream that carries data in both directions the reader of frames must never wait for the
//! program: the program may itself be blocked because its own output cannot leave, and then both
//! would wait for each other for ever. So the reader puts what it got here and goes on, and another
//! task writes it. The queue cannot run over, because the sender may have only so much under way
//! that was not acknowledged, and that much fits in.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tokio::sync::Notify;

use crate::frame::WireError;
use crate::parts::Parts;

#[derive(Debug)]
struct State {
    parts: Parts,
    window: u64,
    received: u64,
    written: u64,
    finished: bool,
    in_gone: bool,
    out_gone: bool,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    filled: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing here can panic half way, so a poisoned lock still holds a whole state.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The end the reader of frames holds.
#[derive(Debug)]
pub struct InboxIn(Arc<Shared>);

/// The end the writer to the program holds.
#[derive(Debug)]
pub struct InboxOut(Arc<Shared>);

/// A queue for a sender that may have `window` bytes under way without an acknowledgement.
pub fn inbox(window: usize) -> (InboxIn, InboxOut) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            parts: Parts::default(),
            window: window as u64,
            received: 0,
            written: 0,
            finished: false,
            in_gone: false,
            out_gone: false,
        }),
        filled: Notify::new(),
    });
    (InboxIn(Arc::clone(&shared)), InboxOut(shared))
}

impl InboxIn {
    /// Takes what a frame brought. Never waits. More than the window allows is an error of the
    /// sender and ends its stream; a program that is gone is an [`io::ErrorKind::BrokenPipe`].
    pub fn push(&self, part: Bytes) -> Result<(), WireError> {
        let mut state = self.0.state();
        if state.out_gone {
            return Err(WireError::Io(io::ErrorKind::BrokenPipe.into()));
        }
        if state.finished && !part.is_empty() {
            return Err(WireError::Bad("data came after the end of the data"));
        }
        let received = state.received + part.len() as u64;
        // What was taken out but not yet written counts as well: nothing of it was acknowledged.
        if received - state.written > state.window {
            return Err(WireError::Bad("more was sent than the window allows"));
        }
        state.received = received;
        state.parts.push(part);
        drop(state);
        self.0.filled.notify_one();
        Ok(())
    }

    /// Says that nothing more comes. The other end sees it after the last part.
    pub fn finish(&self) {
        self.0.state().finished = true;
        self.0.filled.notify_one();
    }

    /// How many bytes ever came in: the offset to go on from after a cut.
    pub fn received(&self) -> u64 {
        self.0.state().received
    }

    /// How many of them the program has: what may be acknowledged.
    pub fn written(&self) -> u64 {
        self.0.state().written
    }
}

impl Drop for InboxIn {
    fn drop(&mut self) {
        self.0.state().in_gone = true;
        self.0.filled.notify_one();
    }
}

impl InboxOut {
    /// The next bytes for the program, or `None` after the last ones.
    ///
    /// `None` also comes when the other end was dropped without [`InboxIn::finish`]; only
    /// [`is_finished`](InboxOut::is_finished) tells an end from a break.
    pub async fn next(&mut self) -> Option<Bytes> {
        loop {
            {
                let mut state = self.0.state();
                if let Some(part) = state.parts.pop() {
                    return Some(part);
                }
                if state.finished || state.in_gone {
                    return None;
                }
            }
            // Only this end waits, and a notification that comes before it does is kept for it.
            self.0.filled.notified().await;
        }
    }

    /// Says that `count` bytes reached the program. They may be acknowledged now, and make room.
    pub fn taken(&self, count: usize) {
        let mut state = self.0.state();
        state.written = (state.written + count as u64).min(state.received);
    }

    /// Whether the sender said that its data ended, as opposed to a stream that broke.
    pub fn is_finished(&self) -> bool {
        self.0.state().finished
    }

    /// How many bytes the program has.
    pub fn written(&self) -> u64 {
        self.0.state().written
    }
}

impl Drop for InboxOut {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.out_gone = true;
        while state.parts.pop().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn one_byte_over_the_window_is_an_error() {
        let (front, mut back) = inbox(8);
        front.push(Bytes::from_static(b"12345")).unwrap();
        front.push(Bytes::from_static(b"678")).unwrap();
        assert!(matches!(
            front.push(Bytes::from_static(b"9")),
            Err(WireError::Bad(_))
        ));
        // Taken out is not written yet, so there is still no room.
        assert_eq!(back.next().await.unwrap(), b"12345678"[..]);
        assert!(front.push(Bytes::from_static(b"9")).is_err());
        back.taken(3);
        front.push(Bytes::from_static(b"9ab")).unwrap();
        assert!(front.push(Bytes::from_static(b"c")).is_err());
        assert_eq!((front.received(), front.written()), (11, 3));
        assert_eq!(back.next().await.unwrap(), b"9ab"[..]);
    }

    #[tokio::test]
    async fn the_end_is_seen_after_the_last_part() {
        let (front, mut back) = inbox(8);
        front.push(Bytes::from_static(b"last")).unwrap();
        front.finish();
        assert!(front.push(Bytes::from_static(b"!")).is_err());
        drop(front);
        assert_eq!(back.next().await.unwrap(), b"last"[..]);
        assert_eq!(back.next().await, None);
        assert_eq!(back.next().await, None);
        assert!(back.is_finished());

        let (front, mut back) = inbox(8);
        front.push(Bytes::from_static(b"part")).unwrap();
        drop(front);
        assert_eq!(back.next().await.unwrap(), b"part"[..]);
        assert_eq!(back.next().await, None);
        assert!(!back.is_finished(), "a break looks like an end");
    }

    #[tokio::test]
    async fn a_program_that_is_gone_is_told_apart() {
        let (front, back) = inbox(8);
        front.push(Bytes::from_static(b"12345678")).unwrap();
        drop(back);
        let error = front.push(Bytes::from_static(b"9")).unwrap_err();
        assert!(
            matches!(&error, WireError::Io(error) if error.kind() == io::ErrorKind::BrokenPipe)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn push_never_waits_and_wakes_the_writer() {
        const PARTS: u32 = 5000;
        let (front, mut back) = inbox(4 * PARTS as usize);
        let writer = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(part) = back.next().await {
                got.extend_from_slice(&part);
                back.taken(part.len());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            got
        });
        let mut sent = Vec::new();
        for number in 0..PARTS {
            let part = number.to_be_bytes();
            sent.extend_from_slice(&part);
            front.push(Bytes::copy_from_slice(&part)).unwrap();
            if number % 100 == 0 {
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        }
        front.finish();
        assert_eq!(writer.await.unwrap(), sent);
        assert_eq!(front.written(), sent.len() as u64);
    }
}
