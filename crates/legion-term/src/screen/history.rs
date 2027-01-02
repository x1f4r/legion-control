//! The lines that have left the screen at the top, in the bytes that paint them again. So a plain
//! line takes as much room as its text, and a hundredth of what its cells would take.

use std::borrow::Cow;
use std::collections::VecDeque;

use alacritty_terminal::term::cell::Cell;

use super::paint::{self, Brush};

/// What stands in front of the bytes of a line: how many they are, so that the oldest line can go.
const FRONT: usize = 3;
/// What stands behind them: how many they are once more, so that the newest line can be found, how
/// many columns the screen had, and whether the line below continues this one.
const BACK: usize = 5;
/// What a line costs besides its bytes.
const ENTRY: usize = FRONT + BACK;

/// The bit beside the number of columns, of which there are never so many.
const RUNS_ON: u16 = 1 << 15;

/// One line of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line<'a> {
    /// Paints it, from a plain pen to a plain pen.
    pub(super) bytes: Cow<'a, [u8]>,
    /// How many columns the screen had.
    pub(super) width: usize,
    /// The line below continues it.
    pub(super) runs_on: bool,
}

/// The newest lines, up to a limit of bytes. That is all the memory they take, and a screen that has
/// few lines takes less.
#[derive(Debug)]
pub(super) struct History {
    /// The lines one behind the other, each between its two ends.
    ring: VecDeque<u8>,
    /// How many lines there are.
    count: usize,
    limit: usize,
    /// The last cell of the last line, if it was left out because a wide character came next that
    /// did not fit. The program may still write something else there.
    left_out: Option<Cell>,
}

impl History {
    pub(super) fn new(limit: usize) -> History {
        History {
            ring: VecDeque::new(),
            count: 0,
            limit,
            left_out: None,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.count
    }

    /// Whether the screen begins in the middle of a line.
    pub(super) fn runs_on(&self) -> bool {
        self.count > 0 && self.edge(self.ring.len()).1 & RUNS_ON != 0
    }

    /// The last line ends where the screen begins, whatever was before.
    pub(super) fn close(&mut self) {
        self.settle(None);
        self.end_line();
    }

    fn end_line(&mut self) {
        // The bit is in the last byte of all.
        if let Some(last) = self.ring.back_mut() {
            *last &= !(RUNS_ON >> 8) as u8;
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
        if missing.is_empty() || self.count == 0 {
            return;
        }
        while self.count > 1 && self.ring.len() + missing.len() > self.limit {
            self.drop_oldest();
        }
        if self.ring.len() + missing.len() > self.limit {
            return;
        }
        let end = self.ring.len();
        let (length, rest) = self.edge(end);
        self.ring.truncate(end - BACK);
        self.grow(missing.len() + BACK);
        self.ring.extend(&missing);
        self.ring.extend(number(length + missing.len()));
        self.ring.extend(rest.to_le_bytes());
        let start = end - ENTRY - length;
        for (at, byte) in number(length + missing.len()).into_iter().enumerate() {
            self.ring[start + at] = byte;
        }
    }

    /// A cell that the line which was just added does not have.
    pub(super) fn leave_out(&mut self, cell: Cell) {
        self.left_out = Some(cell);
    }

    /// Adds a line at the end. The oldest ones make room for it. One that is larger than all the
    /// room is not kept.
    pub(super) fn push(&mut self, bytes: &[u8], width: usize, runs_on: bool) -> bool {
        self.left_out = None;
        let cost = bytes.len() + ENTRY;
        let Ok(width) = u16::try_from(width) else {
            return false;
        };
        if cost > self.limit || bytes.len() >= 1 << (8 * FRONT) || width >= RUNS_ON {
            return false;
        }
        while self.ring.len() + cost > self.limit {
            self.drop_oldest();
        }
        if self.count > 0 && self.edge(self.ring.len()).1 & !RUNS_ON != width {
            // On a screen of this width it would break elsewhere.
            self.end_line();
        }
        self.grow(cost);
        self.ring.extend(number(bytes.len()));
        self.ring.extend(bytes);
        self.ring.extend(number(bytes.len()));
        let rest = width | if runs_on { RUNS_ON } else { 0 };
        self.ring.extend(rest.to_le_bytes());
        self.count += 1;
        true
    }

    /// Takes the last line away again.
    pub(super) fn pop(&mut self) -> Option<Line<'static>> {
        self.left_out = None;
        let Line {
            bytes,
            width,
            runs_on,
        } = self.last(1, usize::MAX).next()?;
        let line = Line {
            bytes: Cow::Owned(bytes.into_owned()),
            width,
            runs_on,
        };
        self.ring
            .truncate(self.ring.len() - ENTRY - line.bytes.len());
        self.count -= 1;
        Some(line)
    }

    pub(super) fn clear(&mut self) {
        *self = History::new(self.limit);
    }

    /// The last lines, at most this many and with at most this many bytes, oldest first. Two bytes
    /// for the end of each line are counted as well.
    pub(super) fn last(&self, count: usize, room: usize) -> Lines<'_> {
        let mut at = self.ring.len();
        let (mut left, mut bytes) = (0, 0);
        while left < count.min(self.count) {
            let (length, _) = self.edge(at);
            bytes += length + 2;
            if bytes > room {
                break;
            }
            at -= ENTRY + length;
            left += 1;
        }
        Lines {
            history: self,
            at,
            left,
            missing: Vec::new(),
        }
    }

    /// The length of the line that ends here, and what stands behind it.
    fn edge(&self, end: usize) -> (usize, u16) {
        let rest = [self.ring[end - 2], self.ring[end - 1]];
        (self.number(end - BACK), u16::from_le_bytes(rest))
    }

    fn number(&self, at: usize) -> usize {
        (at..at + FRONT)
            .rev()
            .fold(0, |number, at| number << 8 | usize::from(self.ring[at]))
    }

    fn drop_oldest(&mut self) {
        if self.count > 0 {
            let length = self.number(0);
            self.ring.drain(..ENTRY + length);
            self.count -= 1;
        }
    }

    /// Makes room for this many bytes, which fit into the limit. What is put aside grows with the
    /// lines and never beyond the limit, so the limit says how much memory they can take.
    fn grow(&mut self, more: usize) {
        let needed = self.ring.len() + more;
        if needed > self.ring.capacity() {
            let whole = needed.max(self.limit.min(2 * self.ring.capacity()));
            self.ring.reserve_exact(whole - self.ring.len());
        }
    }
}

fn number(number: usize) -> [u8; FRONT] {
    [number as u8, (number >> 8) as u8, (number >> 16) as u8]
}

/// Some of the last lines, oldest first.
pub(super) struct Lines<'a> {
    history: &'a History,
    /// Where the next one begins.
    at: usize,
    left: usize,
    missing: Vec<u8>,
}

impl Lines<'_> {
    /// The last one of them ends with this, as [`History::missing`] says.
    pub(super) fn ending(mut self, missing: Vec<u8>) -> Self {
        self.missing = missing;
        self
    }
}

impl<'a> Iterator for Lines<'a> {
    type Item = Line<'a>;

    fn next(&mut self) -> Option<Line<'a>> {
        self.left = self.left.checked_sub(1)?;
        let length = self.history.number(self.at);
        let start = self.at + FRONT;
        self.at += ENTRY + length;
        let (_, rest) = self.history.edge(self.at);
        let (front, back) = self.history.ring.as_slices();
        let end = start + length;
        let mut bytes = match start.checked_sub(front.len()) {
            Some(start) => Cow::Borrowed(&back[start..start + length]),
            None if end <= front.len() => Cow::Borrowed(&front[start..end]),
            None => Cow::Owned([&front[start..], &back[..end - front.len()]].concat()),
        };
        if self.left == 0 && !self.missing.is_empty() {
            bytes.to_mut().append(&mut self.missing);
        }
        Some(Line {
            bytes,
            width: usize::from(rest & !RUNS_ON),
            runs_on: rest & RUNS_ON != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::term::cell::Flags;

    use super::*;

    fn texts(history: &History, count: usize, room: usize) -> Vec<String> {
        history
            .last(count, room)
            .map(|line| String::from_utf8(line.bytes.into_owned()).unwrap())
            .collect()
    }

    #[test]
    fn the_newest_lines_stay_within_the_limit() {
        let limit = 10 * (ENTRY + 4);
        let mut history = History::new(limit);
        for number in 0..1000 {
            history.push(format!("{number:04}").as_bytes(), 80, number % 2 == 0);
            assert!(history.ring.capacity() <= limit);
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
            let all: Vec<Line<'_>> = history.last(usize::MAX, usize::MAX).collect();
            let from = kept.len() - all.len();
            assert!(all.iter().map(|line| &line.bytes[..]).eq(&kept[from..]));
            assert!(history.ring.capacity() <= 3000);
        }
        while let Some(line) = history.pop() {
            assert_eq!(Some(line.bytes.into_owned()), kept.pop());
        }
        assert!(history.ring.is_empty());
    }

    /// The memory for a line is not more than what it is counted with, however short it is.
    #[test]
    fn the_limit_is_all_the_memory_that_lines_take() {
        for (limit, length) in [(1 << 20, 0), (1 << 20, 1), (1 << 20, 60), (100_001, 999)] {
            let mut history = History::new(limit);
            let line = vec![b'x'; length];
            let fits = limit / (length + ENTRY);
            for number in 0..2 * fits {
                assert!(history.push(&line, 80, false));
                assert_eq!(history.len(), fits.min(number + 1));
                let (used, aside) = (history.ring.len(), history.ring.capacity());
                assert!(aside <= limit && aside <= 2 * used.max(ENTRY + length));
            }
        }
    }

    #[test]
    fn what_was_left_out_comes_back_into_the_last_line() {
        let blank = Cell {
            flags: Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE,
            ..Cell::default()
        };
        let wide = Cell {
            c: '\u{4e16}',
            flags: Flags::WIDE_CHAR,
            ..Cell::default()
        };
        // There is room for three of them, and then for the cell only if the oldest goes.
        let mut history = History::new(3 * (ENTRY + 2));
        for next in [Some(&wide), None] {
            history.clear();
            for text in ["ab", "cd", "ef"] {
                assert!(history.push(text.as_bytes(), 3, true));
            }
            history.leave_out(blank.clone());
            let missing = history.missing(next);
            let last: Vec<Line<'_>> = history.last(1, 99).ending(missing).collect();
            let text = last[0].bytes.to_vec();
            history.settle(next);
            assert_eq!(texts(&history, 1, 99), [String::from_utf8(text).unwrap()]);
            assert!(history.ring.capacity() <= 3 * (ENTRY + 2));
            let left = if next.is_some() {
                vec!["ab", "cd", "ef"]
            } else {
                vec!["cd", "ef "]
            };
            assert_eq!(texts(&history, 9, 99), left);
            assert!(history.runs_on());
            history.close();
            assert!(!history.runs_on());
            assert_eq!(history.last(1, 99).next().unwrap().width, 3);
        }
    }

    #[test]
    fn no_limit_means_no_history() {
        let mut history = History::new(0);
        assert!(!history.push(b"", 80, false));
        assert_eq!(history.len(), 0);
    }
}
