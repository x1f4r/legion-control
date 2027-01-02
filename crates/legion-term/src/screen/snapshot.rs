//! Writes the whole state of a terminal as bytes that bring another one to it.

use std::fmt::Write as _;

use alacritty_terminal::grid::{Cursor, Dimensions, Row};
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{CharsetIndex, StandardCharset};

use super::canvas::{Canvas, OTHERS, Page, SETS, TAB, line, row_of};
use super::paint::{self, Brush};

/// The most bytes of a snapshot. With its offset and size it has to fit into one frame, which is
/// 1 MiB ([`legion_wire::MAX_DATA`]).
pub(super) const LARGEST: usize = legion_wire::MAX_DATA - 1024;

/// What is put aside for all that is neither a row nor at the start: the cursors, their links, and
/// a sequence whose end is missing.
const RESERVE: usize = 32 * 1024;

/// Modes that are always named, since a program that ran here before may have left them on: keys of
/// the cursor, the mouse, the focus, and marks around pasted text.
pub(super) const ALWAYS: [u16; 9] = [1, 9, 1000, 1002, 1003, 1004, 1005, 1006, 2004];

/// How many modes go into one sequence. Some terminals take no more than 16.
const TOGETHER: usize = 16;

/// What a snapshot has written so far, and the looks and sets of characters that go with it.
#[derive(Default)]
struct Sketch {
    bytes: Vec<u8>,
    brush: Brush,
    sets: [StandardCharset; 4],
    shift: CharsetIndex,
}

impl Sketch {
    fn add(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn write(&mut self, text: std::fmt::Arguments<'_>) {
        self.bytes.extend_from_slice(text.to_string().as_bytes());
    }

    fn dip(&mut self, cell: &Cell) {
        self.brush.dip(cell, &mut self.bytes);
    }

    fn go(&mut self, row: usize, column: usize) {
        self.write(format_args!("\x1b[{};{}H", row + 1, column + 1));
    }

    fn choose(&mut self, sets: [StandardCharset; 4], shift: CharsetIndex) {
        for (at, (old, new)) in self.sets.into_iter().zip(sets).enumerate() {
            if old != new {
                let name = if new == StandardCharset::Ascii {
                    b'B'
                } else {
                    b'0'
                };
                self.add(&[0x1b, b"()*+"[at], name]);
            }
        }
        if self.shift != shift {
            self.add(match shift {
                CharsetIndex::G0 => &b"\x0f"[..],
                CharsetIndex::G1 => b"\x0e",
                CharsetIndex::G2 => b"\x1bn",
                CharsetIndex::G3 => b"\x1bo",
            });
        }
        (self.sets, self.shift) = (sets, shift);
    }

    /// Puts the cursor behind the last column, where only a character brings it. `cells` are the
    /// row, whose last character is written again.
    fn wait_behind(&mut self, row: usize, cells: &Row<Cell>) {
        let last = cells.len() - 1;
        let wide = cells[Column(last)].flags.contains(Flags::WIDE_CHAR_SPACER);
        let column = last - usize::from(wide);
        self.go(row, column);
        paint::character(&cells[Column(column)], &mut self.brush, &mut self.bytes);
    }

    /// Puts the cursor where a saved one is, with its looks and sets, over these cells.
    fn stand(&mut self, page: &Page, cells: &Row<Cell>) {
        let saved = &page.grid.saved_cursor;
        let row = row_of(saved.point.line);
        if page.saved_origin {
            self.add(b"\x1b[?6h");
        }
        if saved.input_needs_wrap {
            self.wait_behind(row, cells);
        } else {
            self.go(row, saved.point.column.0);
        }
        self.choose(sets_of(saved), page.saved_shift);
        self.dip(&saved.template);
    }

    /// Back to plain text after that.
    fn rest(&mut self, page: &Page) {
        self.choose(Default::default(), CharsetIndex::G0);
        self.brush.rinse(&mut self.bytes);
        if page.saved_origin {
            self.add(b"\x1b[?6l");
        }
    }

    /// Saves the cursor of a page, and clears the screen for its rows.
    fn prepare(&mut self, page: &Page) {
        self.stand(page, &Row::new(page.grid.columns()));
        self.add(b"\x1b7");
        self.rest(page);
        self.add(b"\x1b[H\x1b[J");
    }

    /// The program's wishes for a Kitty keyboard.
    fn keyboards(&mut self, all: &[u8]) {
        // More than any terminal keeps, so that none is left.
        self.add(b"\x1b[<99u");
        let (first, others) = all.split_first().unwrap_or((&0, &[]));
        if *first != 0 {
            self.write(format_args!("\x1b[={first};1u"));
        }
        for flags in others {
            self.write(format_args!("\x1b[>{flags}u"));
        }
    }

    fn modes(&mut self, modes: &[u16], last: char) {
        for some in modes.chunks(TOGETHER) {
            let some: Vec<String> = some.iter().map(u16::to_string).collect();
            self.write(format_args!("\x1b[?{}{last}", some.join(";")));
        }
    }
}

impl Canvas {
    /// The state, with up to `lines` lines of the history. `rest` is what has come of a sequence
    /// whose end is missing.
    pub(super) fn snapshot(&self, lines: usize, rest: &[u8]) -> Vec<u8> {
        let mut sketch = Sketch::default();
        self.begin(&mut sketch);

        let room = LARGEST.saturating_sub(sketch.bytes.len() + RESERVE);
        let continued = lines > 0 && self.history.runs_on();
        let (first, second) = match &self.main {
            Some(main) => (main, Some(rows(&self.page, false, room / 4 * 3))),
            None => (&self.page, None),
        };
        let mut left = room - second.as_ref().map_or(0, Vec::len);
        if second.is_some() {
            left /= 2;
        }
        let shown = rows(first, continued, left);
        let mut history = self.history.last(lines, left.saturating_sub(shown.len()));
        if let Some(past) = history.last_mut() {
            let next = &first.grid[line(0)][Column(0)];
            past.bytes.extend(self.history.missing(Some(next)));
        }

        if second.is_none() {
            sketch.prepare(first);
        } else {
            sketch.add(b"\x1b[H\x1b[J");
        }
        for past in history {
            sketch.add(&past.bytes);
            if !past.runs_on {
                sketch.add(b"\r\n");
            }
        }
        sketch.add(&shown);
        if let Some(second) = second {
            // The change itself saves the cursor.
            let row = first.grid.saved_cursor.point.line;
            sketch.stand(first, &first.grid[row]);
            sketch.add(b"\x1b[?1049h");
            sketch.rest(first);
            if self.kitty {
                sketch.keyboards(&self.page.keyboards);
            }
            sketch.prepare(&self.page);
            sketch.add(&second);
        }
        self.end(&mut sketch);
        sketch.add(rest);
        sketch.bytes
    }

    /// Whatever a terminal may have been through before, and what stands on neither screen.
    fn begin(&self, sketch: &mut Sketch) {
        // The end of a sequence that was cut off. From here to the end, a terminal shows nothing
        // until it has everything.
        sketch.add(b"\x18\x1b\\\x1b[?2026h\x1b[!p\x1b[?1049l\x1b[?6l\x1b[?7h\x1b[4;20l\x1b[r");
        sketch.add(b"\x1b(B\x1b)B\x1b*B\x1b+B\x0f\x1b]8;;\x1b\\\x1b[m");
        let main = self.main.as_ref().unwrap_or(&self.page);
        if self.kitty {
            sketch.keyboards(&main.keyboards);
        }
        if let Some(level) = self.other_keys {
            sketch.write(format_args!("\x1b[>4;{level}m"));
        }
        let mut modes = self.modes.clone();
        for mode in ALWAYS {
            modes.entry(mode).or_insert(false);
        }
        // Some terminals have one place for all of the mouse, so what is off goes first.
        for (on, last) in [(false, 'l'), (true, 'h')] {
            let some: Vec<u16> = modes
                .iter()
                .filter(|(_, is)| **is == on)
                .map(|(mode, _)| *mode)
                .collect();
            sketch.modes(&some, last);
        }
        sketch.add(if self.keypad { b"\x1b=" } else { b"\x1b>" });
        if let Some(style) = self.cursor_style {
            sketch.write(format_args!("\x1b[{style} q"));
        }
        if self.recolored {
            sketch.add(b"\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\");
            sketch.add(b"\x1b]117\x1b\\\x1b]119\x1b\\");
        }
        for (&index, [red, green, blue]) in &self.colors {
            let which = match index.checked_sub(OTHERS) {
                Some(number) => number.to_string(),
                None => format!("4;{index}"),
            };
            sketch.write(format_args!(
                "\x1b]{which};rgb:{red:02x}/{green:02x}/{blue:02x}\x1b\\"
            ));
        }
        for title in &self.titles {
            if let Some(title) = title {
                sketch.write(format_args!("\x1b]2;{title}\x1b\\"));
            }
            sketch.add(b"\x1b[22;2t");
        }
        if let Some(title) = &self.title {
            sketch.write(format_args!("\x1b]2;{title}\x1b\\"));
        }
        let mut stops = String::new();
        if self.tabs_changed {
            // None at all, or the usual ones.
            stops.push_str(if self.tabs_cleared {
                "\x1b[3g"
            } else {
                "\x1b[?5W"
            });
        }
        for (column, &stop) in self.tabs.iter().enumerate() {
            let usual = !self.tabs_cleared && column % TAB == 0;
            if stop != usual {
                let change = if stop { "\x1bH" } else { "\x1b[g" };
                // Writing to a string cannot fail.
                let _ = write!(stops, "\x1b[{}G{change}", column + 1);
            }
        }
        sketch.add(stops.as_bytes());
    }

    /// The margins, the cursor, and the modes that would be in the way before.
    fn end(&self, sketch: &mut Sketch) {
        let cursor = &self.page.grid.cursor;
        let (row, mut column) = self.place();
        if (self.top, self.bottom) != (0, self.rows()) {
            sketch.write(format_args!("\x1b[{};{}r", self.top + 1, self.bottom));
        }
        let mut counted = row;
        if self.origin {
            sketch.add(b"\x1b[?6h");
            counted -= self.top;
        }
        // The program may ask for the last character once more. It is printed at the very end, so
        // that the terminal knows which one that is.
        let last = self.last.map(|c| {
            let end = column + usize::from(cursor.input_needs_wrap);
            let cells = &self.page.grid[line(row)];
            let wide = cells[Column(end - 1)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER);
            let width = 1 + usize::from(wide);
            column = end - width;
            (c, width)
        });
        if cursor.input_needs_wrap && last.is_none() {
            sketch.wait_behind(counted, &self.page.grid[line(row)]);
        } else {
            sketch.go(counted, column);
        }
        sketch.choose(sets_of(cursor), self.shift);
        sketch.dip(&cursor.template);
        if self.insert {
            sketch.add(b"\x1b[4h");
        }
        if self.newline {
            sketch.add(b"\x1b[20h");
        }
        if !self.wraps {
            sketch.add(b"\x1b[?7l");
        }
        sketch.add(if self.cursor_shown {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        });
        if let (Some((_, width)), true) = (last, self.insert) {
            sketch.write(format_args!("\x1b[{width}P"));
        }
        sketch.add(b"\x1b[?2026l");
        if let Some((c, _)) = last {
            sketch.add(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
}

fn sets_of(cursor: &Cursor<Cell>) -> [StandardCharset; 4] {
    SETS.map(|index| cursor.charsets[index])
}

/// The rows of a page one after the other, as a program would print them. If there is not enough
/// room for all, each gets the same share, and those that need more lose their looks or stay empty.
fn rows(page: &Page, continued: bool, room: usize) -> Vec<u8> {
    let count = page.grid.screen_lines();
    let mut out = Vec::new();
    let mut brush = Brush::default();
    let mut runs_on = continued;
    for row in 0..count {
        let cells = &page.grid[line(row)];
        let last = &cells[Column(cells.len() - 1)];
        let skips = row + 1 < count && paint::makes_way(last, &page.grid[line(row + 1)][Column(0)]);
        let left = room.saturating_sub(out.len() + 8);
        if !paint::row(cells, skips, runs_on, left, &mut brush, &mut out) {
            return shares(page, room);
        }
        runs_on = paint::runs_on(cells);
        if !runs_on || row + 1 == count {
            brush.rinse(&mut out);
        }
        if !runs_on && row + 1 < count {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

fn shares(page: &Page, room: usize) -> Vec<u8> {
    let count = page.grid.screen_lines();
    let share = (room / count).saturating_sub(16);
    let mut out = Vec::new();
    for row in 0..count {
        let cells = &page.grid[line(row)];
        let start = out.len();
        let mut brush = Brush::default();
        if paint::row(cells, false, false, share, &mut brush, &mut out) {
            brush.rinse(&mut out);
        } else {
            out.truncate(start);
            paint::plain(cells, false, &mut out);
            if out.len() - start > share {
                out.truncate(start);
            }
        }
        if row + 1 < count {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}
