//! Bytes in the order they came, for [`Tape`](crate::tape::Tape) and [`inbox`](crate::inbox).

use std::collections::VecDeque;
use std::mem;

use bytes::{Bytes, BytesMut};

/// A part below this size is copied beside its neighbours. A queue of single bytes would otherwise
/// cost many times what it holds, and each part could keep the whole buffer it was cut from alive.
const SMALL: usize = 1024;
/// How much small parts are gathered into one.
const TOGETHER: usize = 16 * 1024;

/// A queue of bytes that costs about what it holds, however they were cut.
#[derive(Debug, Default)]
pub(crate) struct Parts {
    whole: VecDeque<Bytes>,
    /// Small parts that came last, already in one piece.
    last: BytesMut,
    len: usize,
}

impl Parts {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn push(&mut self, part: Bytes) {
        if part.is_empty() {
            return;
        }
        self.len += part.len();
        if part.len() < SMALL {
            self.last.extend_from_slice(&part);
            if self.last.len() >= TOGETHER {
                self.close_last();
            }
        } else {
            self.close_last();
            self.whole.push_back(part);
        }
    }

    /// The oldest part, in whatever size it is kept.
    pub(crate) fn pop(&mut self) -> Option<Bytes> {
        let part = self
            .whole
            .pop_front()
            .or_else(|| (!self.last.is_empty()).then(|| mem::take(&mut self.last).freeze()))?;
        self.len -= part.len();
        Some(part)
    }

    /// Forgets the oldest `count` bytes.
    pub(crate) fn skip(&mut self, mut count: usize) {
        self.len -= count.min(self.len);
        while count > 0 {
            let Some(front) = self.whole.front_mut() else {
                let _ = self.last.split_to(count.min(self.last.len()));
                return;
            };
            if front.len() > count {
                let _ = front.split_to(count);
                return;
            }
            count -= front.len();
            self.whole.pop_front();
        }
    }

    /// Everything but the oldest `skip` bytes.
    pub(crate) fn since(&self, mut skip: usize) -> Vec<Bytes> {
        let mut parts = Vec::new();
        for part in &self.whole {
            if skip >= part.len() {
                skip -= part.len();
            } else {
                parts.push(part.slice(skip..));
                skip = 0;
            }
        }
        if skip < self.last.len() {
            parts.push(Bytes::copy_from_slice(&self.last[skip..]));
        }
        parts
    }

    fn close_last(&mut self) {
        if !self.last.is_empty() {
            self.whole.push_back(mem::take(&mut self.last).freeze());
        }
    }
}
