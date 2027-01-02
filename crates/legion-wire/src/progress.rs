//! Whether work is in progress on a stream of calls, seen from outside.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::time::Instant;

use crate::frame::{self, tag};

/// How far one direction has come.
#[derive(Default)]
struct Direction {
    /// A head that is not all there yet.
    head: Vec<u8>,
    /// What is left of the body of the frame under way.
    body: u64,
    /// Whether that frame is a [`tag::MARK`].
    marked: bool,
    /// The marks that began, and the ones that are through.
    began: u64,
    through: u64,
    /// It is not in the form of frames, so nothing more can be told from it.
    lost: bool,
}

impl Direction {
    fn feed(&mut self, mut bytes: &[u8]) {
        while !self.lost {
            if self.body > 0 {
                let here = self.body.min(bytes.len() as u64);
                self.body -= here;
                bytes = &bytes[here as usize..];
                if self.body > 0 {
                    return;
                }
                self.end_frame();
            }
            let Some((first, rest)) = bytes.split_first() else {
                return;
            };
            bytes = rest;
            self.head.push(*first);
            match frame::head(&self.head) {
                Ok(None) => {}
                Ok(Some(head)) => {
                    self.head.clear();
                    self.body = head.len;
                    self.marked = head.tag == tag::MARK;
                    self.began += u64::from(self.marked);
                    if self.body == 0 {
                        self.end_frame();
                    }
                }
                Err(_) => self.lost = true,
            }
        }
    }

    fn end_frame(&mut self) {
        self.through += u64::from(self.marked);
        self.marked = false;
    }
}

struct Seen {
    to_far: Direction,
    to_near: Direction,
    moved: Instant,
}

/// Work in progress on one stream of calls, from the heads of its frames alone, so also where they
/// are packed. Whoever passes the bytes on feeds it, in any pieces.
///
/// A line with an `id` ends in a [`tag::MARK`] frame in both directions, so the calls in progress
/// are the marks of the one less those of the other. A call counts from the head of its request on
/// until its reply has passed to the last byte.
#[derive(Clone)]
pub struct Progress(Arc<Mutex<Seen>>);

impl Progress {
    /// Nothing has passed yet.
    pub fn new() -> Progress {
        Progress(Arc::new(Mutex::new(Seen {
            to_far: Direction::default(),
            to_near: Direction::default(),
            moved: Instant::now(),
        })))
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the bytes that pass, without the kind byte of the stream.
    pub fn feed(&self, to_far: bool, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut seen = self.seen();
        seen.moved = Instant::now();
        if to_far {
            seen.to_far.feed(bytes);
        } else {
            seen.to_near.feed(bytes);
        }
    }

    /// How many calls have no reply yet.
    pub fn calls(&self) -> u64 {
        let seen = self.seen();
        seen.to_far.began.saturating_sub(seen.to_near.through)
    }

    /// When the last byte passed.
    pub fn moved(&self) -> Instant {
        self.seen().moved
    }
}

impl Default for Progress {
    fn default() -> Progress {
        Progress::new()
    }
}

impl fmt::Debug for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Progress({} calls)", self.calls())
    }
}
