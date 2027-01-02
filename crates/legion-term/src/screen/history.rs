//! The lines that have left the screen at the top, in the bytes that paint them again. So a plain
//! line takes as much room as its text, and a hundredth of what its cells would take.

use std::collections::VecDeque;

use alacritty_terminal::term::cell::Cell;

use super::paint::{self, Brush};

/// What a line costs besides its bytes.
const ENTRY: usize = std::mem::size_of::<Entry>();

/// What is known of one line. Its bytes are in the same order as the lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    length: u32,
    width: u16,
    /// The line below continues it, because it was too long for the screen.
    runs_on: bool,
}

/// One line of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    /// Paints it, from a plain pen to a plain pen.
    pub(super) bytes: Vec<u8>,
    /// How many columns the screen had.
    pub(super) width: usize,
    /// The line below continues it.
    pub(super) runs_on: bool,
}

/// The newest lines, up to a limit of bytes.
#[derive(Debug)]
pub(super) struct History {
    bytes: VecDeque<u8>,
    lines: VecDeque<Entry>,
    limit: usize,
    /// The last cell of the last line, if it was left out because a wide character came next that
    /// did not fit. The program may still write something else there.
    left_out: Option<Cell>,
}

impl History {
    pub(super) fn new(limit: usize) -> History {
        History {
            bytes: VecDeque::new(),
            lines: VecDeque::new(),
            limit,
            left_out: None,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.lines.len()
    }

    /// Whether the screen begins in the middle of a line.
    pub(super) fn runs_on(&self) -> bool {
        self.lines.back().is_some_and(|line| line.runs_on)
    }

    /// The last line ends where the screen begins, whatever was before.
    pub(super) fn close(&mut self) {
        self.settle(None);
        if let Some(line) = self.lines.back_mut() {
            line.runs_on = false;
        }
    }

    /// What is missing at the end of the last line now that `next` is the first cell below it.
    pub(super) fn missing(&self, next: Option<&Cell>) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Some(cell) = &self.left_out
            && !next.is_some_and(|next| paint::makes_way(cell, next))
        {
            let mut brush = Brush::default();
            paint::character(cell, &mut brush, &mut bytes);
            brush.rinse(&mut bytes);
        }
        bytes
    }

    /// From here on `next` stays below the last line, or nothing does that belongs to it.
    pub(super) fn settle(&mut self, next: Option<&Cell>) {
        let missing = self.missing(next);
        self.left_out = None;
        if let Some(line) = self.lines.back_mut() {
            line.length += missing.len() as u32;
            self.bytes.extend(&missing);
        }
    }

    /// A cell that the line which was just added does not have.
    pub(super) fn leave_out(&mut self, cell: Cell) {
        self.left_out = Some(cell);
    }

    /// Adds a line at the end. The oldest ones make room for it.
    pub(super) fn push(&mut self, bytes: &[u8], width: usize, runs_on: bool) {
        self.left_out = None;
        let (Ok(length), Ok(width)) = (u32::try_from(bytes.len()), u16::try_from(width)) else {
            return;
        };
        let cost = bytes.len() + ENTRY;
        if cost > self.limit {
            return;
        }
        while self.bytes.len() + self.lines.len() * ENTRY + cost > self.limit {
            let Some(oldest) = self.lines.pop_front() else {
                break;
            };
            self.bytes.drain(..oldest.length as usize);
        }
        if let Some(last) = self.lines.back_mut()
            && last.width != width
        {
            // On a screen of this width it would break elsewhere.
            last.runs_on = false;
        }
        self.bytes.extend(bytes);
        self.lines.push_back(Entry {
            length,
            width,
            runs_on,
        });
    }

    /// Takes the last line away again.
    pub(super) fn pop(&mut self) -> Option<Line> {
        self.left_out = None;
        let line = self.last(1, usize::MAX).pop()?;
        self.lines.pop_back();
        self.bytes.truncate(self.bytes.len() - line.bytes.len());
        Some(line)
    }

    pub(super) fn clear(&mut self) {
        *self = History::new(self.limit);
    }

    /// The last lines, at most this many and with at most this many bytes, oldest first. Two bytes
    /// for the end of each line are counted as well.
    pub(super) fn last(&self, count: usize, room: usize) -> Vec<Line> {
        let mut start = self.bytes.len();
        let mut lines = Vec::new();
        for entry in self.lines.iter().rev().take(count) {
            let length = entry.length as usize;
            if self.bytes.len() - start + length + 2 * (lines.len() + 1) > room {
                break;
            }
            start -= length;
            lines.push(Line {
                bytes: self.part(start, length),
                width: usize::from(entry.width),
                runs_on: entry.runs_on,
            });
        }
        lines.reverse();
        lines
    }

    fn part(&self, start: usize, length: usize) -> Vec<u8> {
        let (front, back) = self.bytes.as_slices();
        let mut part = Vec::with_capacity(length);
        if let Some(rest) = front.get(start..) {
            part.extend_from_slice(&rest[..length.min(rest.len())]);
        }
        let missing = length - part.len();
        let from = (start + part.len()).saturating_sub(front.len());
        part.extend_from_slice(&back[from..from + missing]);
        part
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(history: &History, count: usize, room: usize) -> Vec<String> {
        history
            .last(count, room)
            .into_iter()
            .map(|line| String::from_utf8(line.bytes).unwrap())
            .collect()
    }

    #[test]
    fn the_newest_lines_stay_within_the_limit() {
        let limit = 10 * (ENTRY + 4);
        let mut history = History::new(limit);
        for number in 0..1000 {
            history.push(format!("{number:04}").as_bytes(), 80, number % 2 == 0);
            assert!(history.bytes.len() + history.len() * ENTRY <= limit);
        }
        assert_eq!(history.len(), 10);
        assert_eq!(texts(&history, 2, 99), ["0998", "0999"]);
        assert_eq!(texts(&history, 99, 17), ["0998", "0999"]);
        assert_eq!(texts(&history, 99, 999).len(), 10);
        assert!(!history.runs_on());
        let last = history.pop().unwrap();
        assert_eq!(
            (&last.bytes[..], last.width, last.runs_on),
            (&b"0999"[..], 80, false)
        );
        assert!(history.runs_on());
        history.close();
        assert!(!history.runs_on());
        // One that is larger than all the room is not kept, and throws nothing else out.
        history.push(&[b'x'; 1000], 80, false);
        assert_eq!(texts(&history, 1, 99), ["0998"]);
        history.clear();
        assert_eq!((history.len(), history.pop()), (0, None));
    }

    #[test]
    fn lines_of_any_length_come_back_as_they_were() {
        let mut history = History::new(3000);
        let mut kept: Vec<Vec<u8>> = Vec::new();
        for number in 0..2000usize {
            let line = vec![(number % 251) as u8; number * 7 % 97];
            history.push(&line, 80, false);
            kept.push(line);
            let all = history.last(usize::MAX, usize::MAX);
            let from = kept.len() - all.len();
            assert!(all.iter().map(|line| &line.bytes).eq(&kept[from..]));
        }
        while let Some(line) = history.pop() {
            assert_eq!(Some(line.bytes), kept.pop());
        }
        assert!(history.bytes.is_empty());
    }

    #[test]
    fn no_limit_means_no_history() {
        let mut history = History::new(0);
        history.push(b"", 80, false);
        assert_eq!(history.len(), 0);
    }
}
