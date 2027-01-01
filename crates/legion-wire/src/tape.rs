//! What was sent and not yet acknowledged, so that it can be sent again after a cut.

use bytes::Bytes;

use crate::parts::Parts;

/// The newest bytes of a stream, each at its offset from the start of it. The sender pushes what it
/// sends, frees what the other side acknowledges, and after a cut asks for everything since the
/// offset the other side names.
#[derive(Debug)]
pub struct Tape {
    parts: Parts,
    base: u64,
    limit: usize,
}

/// What an offset of the other side can be wrong in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TapeError {
    /// Bytes were asked for that were acknowledged before and are gone.
    #[error("the bytes before {oldest} are gone")]
    Gone {
        /// The oldest offset that is still there.
        oldest: u64,
    },
    /// An offset beyond everything that was ever sent.
    #[error("only {end} bytes were sent")]
    Beyond {
        /// One past the newest offset.
        end: u64,
    },
}

impl Tape {
    /// An empty tape that has room for `limit` bytes. Memory is taken as it fills.
    pub fn new(limit: usize) -> Tape {
        Tape {
            parts: Parts::default(),
            base: 0,
            limit,
        }
    }

    /// How many bytes may be pushed now. At 0 the sender stops reading its source.
    pub fn room(&self) -> usize {
        self.limit.saturating_sub(self.parts.len())
    }

    /// Adds what is being sent. The caller keeps to [`room`](Tape::room); what goes beyond it is
    /// kept all the same, because a byte that was sent and not kept could be lost.
    pub fn push(&mut self, part: Bytes) {
        self.parts.push(part);
    }

    /// Frees everything before `to`. An acknowledgement that is older than the last one changes
    /// nothing; one beyond the end is an error of the other side, and changes nothing either.
    pub fn ack(&mut self, to: u64) -> Result<(), TapeError> {
        if to > self.end() {
            return Err(TapeError::Beyond { end: self.end() });
        }
        if let Ok(count) = usize::try_from(to.saturating_sub(self.base)) {
            self.parts.skip(count);
            self.base = self.base.max(to);
        }
        Ok(())
    }

    /// Everything from `from` on, to be sent again.
    pub fn since(&self, from: u64) -> Result<Vec<Bytes>, TapeError> {
        if from > self.end() {
            return Err(TapeError::Beyond { end: self.end() });
        }
        from.checked_sub(self.base)
            .and_then(|skip| usize::try_from(skip).ok())
            .map(|skip| self.parts.since(skip))
            .ok_or(TapeError::Gone { oldest: self.base })
    }

    /// The offset of the oldest byte that is still here.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The offset after the newest byte, which is how many were ever pushed.
    pub fn end(&self) -> u64 {
        self.base + self.parts.len() as u64
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn joined(parts: &[Bytes]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn keeps_what_is_not_acknowledged() {
        let mut tape = Tape::new(10);
        assert_eq!((tape.base(), tape.end(), tape.room()), (0, 0, 10));
        tape.push(Bytes::from_static(b"hello"));
        tape.push(Bytes::from_static(b"wor"));
        assert_eq!((tape.base(), tape.end(), tape.room()), (0, 8, 2));
        assert_eq!(joined(&tape.since(0).unwrap()), b"hellowor");
        assert_eq!(joined(&tape.since(6).unwrap()), b"or");
        assert_eq!(joined(&tape.since(8).unwrap()), b"");

        tape.ack(4).unwrap();
        assert_eq!((tape.base(), tape.end(), tape.room()), (4, 8, 6));
        assert_eq!(joined(&tape.since(4).unwrap()), b"owor");
        // An old acknowledgement that was overtaken on the way.
        tape.ack(2).unwrap();
        assert_eq!(tape.base(), 4);

        assert_eq!(tape.since(3), Err(TapeError::Gone { oldest: 4 }));
        assert_eq!(tape.since(9), Err(TapeError::Beyond { end: 8 }));
        assert_eq!(tape.ack(9), Err(TapeError::Beyond { end: 8 }));
        assert_eq!((tape.base(), tape.end()), (4, 8));

        tape.ack(8).unwrap();
        assert_eq!((tape.base(), tape.end(), tape.room()), (8, 8, 10));
    }

    #[test]
    fn a_tape_that_is_too_full_keeps_everything() {
        let mut tape = Tape::new(4);
        tape.push(Bytes::from_static(b"longer"));
        assert_eq!(tape.room(), 0);
        assert_eq!(joined(&tape.since(0).unwrap()), b"longer");
    }

    proptest! {
        /// Against the plain list of bytes, with parts below and above the size that is gathered.
        #[test]
        fn is_the_end_of_the_list(steps in prop::collection::vec((0usize..3000, 0u64..4000), 1..40)) {
            let mut all = Vec::new();
            let mut tape = Tape::new(1 << 20);
            for (size, ack) in steps {
                let part: Vec<u8> = (0..size).map(|at| ((all.len() + at) % 251) as u8).collect();
                all.extend_from_slice(&part);
                tape.push(Bytes::from(part));
                let to = (tape.base() + ack).min(all.len() as u64);
                tape.ack(to).unwrap();
                prop_assert_eq!((tape.base(), tape.end()), (to, all.len() as u64));
                let middle = to + (all.len() as u64 - to) / 2;
                for from in [to, middle, all.len() as u64] {
                    prop_assert_eq!(&tape.since(from).unwrap().concat()[..], &all[from as usize..]);
                }
            }
        }
    }
}
