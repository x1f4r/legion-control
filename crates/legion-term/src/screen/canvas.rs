//! Paints what a program prints, as a terminal does.
//!
//! The cells, their widths and how rows scroll come from `alacritty_terminal`. Its `Term` is not
//! used for the rest: it keeps to itself what a snapshot needs, such as the margins, the tab stops
//! and the screen that is not shown, and it holds on to texts of any length. So a program could fill
//! the memory of the holder.

use std::collections::BTreeMap;

use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{CharsetIndex, Color, StandardCharset};

use super::history::History;
use super::paint::Keeper;
use super::pen;
use super::width::Ruler;

/// The largest size. Larger ones cost too much time for a single sequence, such as one that clears
/// the screen, and a terminal on the largest monitors has about as many cells.
const MOST_COLUMNS: usize = 4096;
const MOST_ROWS: usize = 4096;
const MOST_CELLS: usize = 1 << 18;

/// Marks that one character can carry. Terminals differ here, and people need two or three.
const MARKS: usize = 8;
/// Columns between two tab stops.
pub(super) const TAB: usize = 8;

/// One of the two screens.
#[derive(Clone, Debug)]
pub(super) struct Page {
    pub(super) grid: Grid<Cell>,
    /// What belongs to the saved cursor besides what the grid keeps of it.
    pub(super) saved_origin: bool,
    pub(super) saved_shift: CharsetIndex,
    /// What the program asked of a Kitty keyboard. The last entry counts.
    pub(super) keyboards: Vec<u8>,
}

impl Page {
    pub(super) fn new(columns: usize, rows: usize) -> Page {
        Page {
            grid: Grid::new(rows, columns, 0),
            saved_origin: false,
            saved_shift: CharsetIndex::G0,
            keyboards: vec![0],
        }
    }

    /// As it was when it was new. What was never written costs nothing here.
    pub(super) fn clear(&mut self) {
        self.grid.reset::<Color>();
        self.saved_origin = false;
        self.saved_shift = CharsetIndex::G0;
        self.keyboards = vec![0];
    }
}

/// The state of a terminal.
pub(super) struct Canvas {
    pub(super) page: Page,
    /// The main screen, while the second one is shown.
    pub(super) main: Option<Page>,
    /// An empty page for the second screen, while the main one is shown. A program that changes
    /// between them all the time would otherwise make a new one each time.
    pub(super) spare: Option<Page>,
    pub(super) history: History,
    /// The margins: the first row between them, and the first one below.
    pub(super) top: usize,
    pub(super) bottom: usize,
    pub(super) tabs: Vec<bool>,
    /// The program has changed the tab stops, perhaps back.
    pub(super) tabs_changed: bool,
    /// The program has removed all tab stops at once, so there are none beyond the edge either.
    pub(super) tabs_cleared: bool,
    pub(super) shift: CharsetIndex,
    pub(super) insert: bool,
    pub(super) newline: bool,
    pub(super) origin: bool,
    pub(super) wraps: bool,
    pub(super) cursor_shown: bool,
    pub(super) keypad: bool,
    /// Modes that only the terminal of a viewer acts on, and how the program left them.
    pub(super) modes: BTreeMap<u16, bool>,
    pub(super) cursor_style: Option<u16>,
    pub(super) kitty: bool,
    pub(super) other_keys: Option<u16>,
    /// Colours that the program has changed: 0 to 255, and the others by the number of their
    /// sequence behind [`OTHERS`].
    pub(super) colors: BTreeMap<u16, [u8; 3]>,
    /// It has changed some, perhaps back.
    pub(super) recolored: bool,
    pub(super) title: Option<String>,
    pub(super) titles: Vec<Option<String>>,
    /// The last character, as it came, as long as nothing else came after it.
    pub(super) last: Option<char>,
    pub(super) links: Links,
    pub(super) ruler: Ruler,
    keeper: Keeper,
}

/// Where the colours begin that are no part of the palette, such as the one of plain text.
pub(super) const OTHERS: u16 = 1000;

/// Keeps count of the links in the cells.
#[derive(Debug, Default)]
pub(super) struct Links {
    /// At least as many bytes as they take.
    pub(super) bytes: usize,
    /// How many came since the last count.
    pub(super) since: usize,
}

impl Canvas {
    pub(super) fn new(columns: usize, rows: usize, history: usize) -> Canvas {
        let (columns, rows) = bounded(columns, rows);
        Canvas::on(Page::new(columns, rows), History::new(history))
    }

    /// A new terminal on an empty page.
    fn on(page: Page, history: History) -> Canvas {
        let (columns, rows) = (page.grid.columns(), page.grid.screen_lines());
        Canvas {
            page,
            main: None,
            spare: None,
            history,
            top: 0,
            bottom: rows,
            tabs: (0..columns).map(|column| column % TAB == 0).collect(),
            tabs_changed: false,
            tabs_cleared: false,
            shift: CharsetIndex::G0,
            insert: false,
            newline: false,
            origin: false,
            wraps: true,
            cursor_shown: true,
            keypad: false,
            modes: BTreeMap::new(),
            cursor_style: None,
            kitty: false,
            other_keys: None,
            colors: BTreeMap::new(),
            recolored: false,
            title: None,
            titles: Vec::new(),
            last: None,
            links: Links::default(),
            ruler: Ruler::new(),
            keeper: Keeper::default(),
        }
    }

    /// Everything as it was at first, but for what a viewer that missed this may still have from
    /// before. A snapshot has to name that again.
    pub(super) fn reset(&mut self) {
        self.show_main();
        self.page.clear();
        self.history.clear();
        let page = std::mem::replace(&mut self.page, Page::new(2, 1));
        let history = std::mem::replace(&mut self.history, History::new(0));
        let old = std::mem::replace(self, Canvas::on(page, history));
        (self.spare, self.ruler) = (old.spare, old.ruler);
        (self.title, self.titles) = (old.title, old.titles);
        self.modes = old.modes.into_keys().map(|mode| (mode, false)).collect();
        self.tabs_changed = old.tabs_changed;
        (self.kitty, self.recolored) = (old.kitty, old.recolored);
        self.cursor_style = old.cursor_style.map(|_| 0);
        self.other_keys = old.other_keys.map(|_| 0);
    }

    pub(super) fn columns(&self) -> usize {
        self.page.grid.columns()
    }

    pub(super) fn rows(&self) -> usize {
        self.page.grid.screen_lines()
    }

    /// Row and column of the cursor.
    pub(super) fn place(&self) -> (usize, usize) {
        let point = self.page.grid.cursor.point;
        (row_of(point.line), point.column.0)
    }

    /// The cursor stands behind the last column, and the next character goes to the next row.
    pub(super) fn pending(&self) -> bool {
        self.page.grid.cursor.input_needs_wrap
    }

    /// Puts the cursor somewhere on the screen.
    pub(super) fn go(&mut self, row: usize, column: usize) {
        let (row, column) = (row.min(self.rows() - 1), column.min(self.columns() - 1));
        let cursor = &mut self.page.grid.cursor;
        cursor.point.line = line(row);
        cursor.point.column = Column(column);
        cursor.input_needs_wrap = false;
    }

    /// Puts it where the program counts from, which may be the first margin.
    pub(super) fn go_counted(&mut self, row: usize, column: usize) {
        if self.origin {
            self.go((self.top + row).min(self.bottom - 1), column);
        } else {
            self.go(row, column);
        }
    }

    pub(super) fn pen(&mut self) -> &mut Cell {
        &mut self.page.grid.cursor.template
    }

    pub(super) fn cells(&mut self, row: usize) -> &mut Row<Cell> {
        &mut self.page.grid[line(row)]
    }

    // Text.

    /// Text and single control characters, never cut inside a character.
    pub(super) fn print(&mut self, mut text: &[u8]) {
        while let Some(&first) = text.first() {
            let same = |byte: &u8| match first {
                0x20..=0x7e => (0x20..0x7f).contains(byte),
                0x80.. => *byte >= 0x80,
                _ => false,
            };
            let length = text.iter().take_while(|byte| same(byte)).count().max(1);
            let (now, rest) = text.split_at(length);
            match first {
                0x20..=0x7e => self.print_ascii(now),
                0x80.. => {
                    for chunk in now.utf8_chunks() {
                        chunk.valid().chars().for_each(|c| self.put(c));
                        if !chunk.invalid().is_empty() {
                            self.put(char::REPLACEMENT_CHARACTER);
                        }
                    }
                }
                _ => self.control(first),
            }
            text = rest;
        }
    }

    /// Nearly all of any output passes here.
    pub(super) fn print_ascii(&mut self, mut text: &[u8]) {
        self.last = text.last().copied().map(char::from);
        let set = self.page.grid.cursor.charsets[self.shift];
        let columns = self.columns();
        while !text.is_empty() {
            self.wrap_if_due();
            let (row, column) = self.place();
            let (now, rest) = text.split_at(text.len().min(columns - column));
            let end = column + now.len();
            if column == 0 {
                self.unbind(row);
            }
            self.make_way(row, column, end);
            let Cell {
                fg,
                bg,
                flags,
                extra,
                ..
            } = self.pen().clone();
            let cells = &mut self.cells(row)[Column(column)..Column(end)];
            for (cell, &byte) in cells.iter_mut().zip(now) {
                cell.c = char::from(byte);
                (cell.fg, cell.bg, cell.flags) = (fg, bg, flags);
                if cell.extra.is_some() || extra.is_some() {
                    cell.extra.clone_from(&extra);
                }
            }
            if set != StandardCharset::Ascii {
                for cell in cells {
                    cell.c = set.map(cell.c);
                }
            }
            self.advance(end);
            text = rest;
        }
    }

    /// Any other character.
    pub(super) fn put(&mut self, c: char) {
        if let '\u{80}'..='\u{9f}' = c {
            // The second set of control characters, in the form of one character. Each means the
            // same as `ESC` and a letter.
            self.last = None;
            return self.escape(0, (u32::from(c) as u8) - 0x40);
        }
        let width = self.ruler.width(c);
        if width == 0 {
            self.last = None;
            return self.mark(c);
        }
        let columns = self.columns();
        self.wrap_if_due();
        let (mut row, mut column) = self.place();
        if column + width > columns {
            if !self.wraps {
                self.last = None;
                return;
            }
            // It does not fit into the last column, which stays empty.
            self.make_way(row, column, columns);
            let skipped = if self.insert {
                // The wide character is going to move the row below, which ends what was between
                // the two.
                Flags::empty()
            } else {
                Flags::LEADING_WIDE_CHAR_SPACER
            };
            self.write(row, column, ' ', skipped);
            self.wrap();
            (row, column) = self.place();
        }
        self.last = Some(c);
        if column == 0 && width == 1 {
            self.unbind(row);
        }
        self.make_way(row, column, column + width);
        if width == 2 {
            self.write(row, column + 1, ' ', Flags::WIDE_CHAR_SPACER);
            self.write(row, column, c, Flags::WIDE_CHAR);
        } else {
            self.write(row, column, c, Flags::empty());
        }
        self.advance(column + width);
    }

    /// Writes one cell with the looks of the pen.
    fn write(&mut self, row: usize, column: usize, c: char, part: Flags) {
        let grid = &mut self.page.grid;
        let pen = &grid.cursor.template;
        let (fg, bg, flags) = (pen.fg, pen.bg, pen.flags);
        let extra = pen.extra.clone();
        let cell = &mut grid[line(row)][Column(column)];
        cell.c = c;
        (cell.fg, cell.bg, cell.flags) = (fg, bg, flags | part);
        if cell.extra.is_some() || extra.is_some() {
            cell.extra = extra;
        }
    }

    /// A mark over the character before the cursor.
    fn mark(&mut self, c: char) {
        let (row, mut column) = self.place();
        if !self.pending() {
            column = column.saturating_sub(1);
        }
        let cells = self.cells(row);
        if cells[Column(column)]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER)
        {
            column = column.saturating_sub(1);
        }
        let cell = &mut cells[Column(column)];
        if cell.zerowidth().is_none_or(|marks| marks.len() < MARKS) {
            cell.push_zerowidth(c);
        }
    }

    /// Makes the cells of a row ready to be written: with the rest moved on if the program inserts.
    fn make_way(&mut self, row: usize, from: usize, to: usize) {
        if self.insert {
            self.insert_cells(row, from, to - from);
        } else {
            self.part(row, from);
            self.part(row, to);
        }
    }

    fn advance(&mut self, column: usize) {
        let columns = self.columns();
        let cursor = &mut self.page.grid.cursor;
        cursor.input_needs_wrap = column >= columns;
        cursor.point.column = Column(column.min(columns - 1));
    }

    fn wrap_if_due(&mut self) {
        if self.pending() && self.wraps {
            self.wrap();
        }
    }

    /// Goes on in the next row, as part of the same line.
    fn wrap(&mut self) {
        let (row, _) = self.place();
        if row + 1 == self.bottom || row + 1 < self.rows() {
            let last = Column(self.columns() - 1);
            self.cells(row)[last].flags.insert(Flags::WRAPLINE);
        } else {
            // Below the margins there is nowhere to go, so it writes over the same row.
            self.close(row);
        }
        self.down(true);
        let (row, _) = self.place();
        self.go(row, 0);
    }

    /// One row down. At the bottom everything moves up instead.
    pub(super) fn down(&mut self, runs_on: bool) {
        let (row, _) = self.place();
        if row + 1 == self.bottom {
            self.scroll_up(self.top, self.bottom, 1, self.top == 0, runs_on);
        } else if row + 1 < self.rows() {
            self.page.grid.cursor.point.line += 1;
        }
        self.settle();
    }

    pub(super) fn up(&mut self) {
        let (row, _) = self.place();
        if row == self.top {
            self.scroll_down(self.top, self.bottom, 1);
        } else if row > 0 {
            self.page.grid.cursor.point.line -= 1;
        }
        self.settle();
    }

    // Rows and cells.

    /// Moves rows up, and new ones come in below. On the main screen, those that leave it go into
    /// the history if `keep` says so. With `runs_on` the last row continues in the new one.
    pub(super) fn scroll_up(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        keep: bool,
        runs_on: bool,
    ) {
        let count = count.min(bottom - top);
        if count == 0 {
            return;
        }
        if !runs_on {
            self.close(bottom - 1);
        }
        if top > 0 {
            self.close(top - 1);
        }
        if keep && self.main.is_none() {
            for row in 0..count {
                self.keep(row);
            }
        } else {
            self.unbind(top);
        }
        self.page
            .grid
            .scroll_up::<Color>(&(line(top)..line(bottom)), count);
    }

    pub(super) fn scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        let count = count.min(bottom - top);
        if count == 0 {
            return;
        }
        self.unbind(top);
        if count < bottom - top {
            self.close(bottom - 1 - count);
        }
        if top > 0 {
            self.close(top - 1);
        }
        self.page
            .grid
            .scroll_down::<Color>(&(line(top)..line(bottom)), count);
    }

    /// Puts a row into the history.
    fn keep(&mut self, row: usize) {
        let grid = &self.page.grid;
        let next = (row + 1 < grid.screen_lines()).then(|| &grid[line(row + 1)]);
        self.keeper.store(&grid[line(row)], next, &mut self.history);
    }

    /// A row ends where it ends: the one below is no longer a part of the same line.
    fn close(&mut self, row: usize) {
        close(self.cells(row));
    }

    /// Takes a wide character apart whose second half would begin at this column, because one of
    /// the halves is about to change.
    fn part(&mut self, row: usize, column: usize) {
        if part(self.cells(row), column) && column == 1 {
            self.unbind(row);
        }
    }

    /// The first cell of a row is about to become something else than a wide character, or one from
    /// elsewhere. If it was one that did not fit into the row above, the cell that was left empty
    /// there is a blank like any other from now on.
    pub(super) fn unbind(&mut self, row: usize) {
        if row > 0 {
            let last = Column(self.columns() - 1);
            let above = self.cells(row - 1);
            if above[last].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                above[last].flags.remove(Flags::LEADING_WIDE_CHAR_SPACER);
            }
        } else if self.main.is_none() {
            self.history.settle(None);
        }
    }

    /// Clears cells. They take the colour behind the text, as the newest terminals do it.
    pub(super) fn erase(&mut self, row: usize, from: usize, to: usize) {
        if from == 0 {
            self.unbind(row);
        }
        self.part(row, from);
        self.part(row, to);
        let blank = Cell::from(self.pen().bg);
        self.cells(row)[Column(from)..Column(to)].fill(blank);
    }

    pub(super) fn erase_rows(&mut self, from: usize, to: usize) {
        if from < to {
            self.unbind(from);
            self.page
                .grid
                .reset_region::<Color, _>(line(from)..line(to));
        }
    }

    pub(super) fn insert_cells(&mut self, row: usize, column: usize, count: usize) {
        let columns = self.columns();
        let count = count.min(columns - column);
        self.close(row);
        self.part(row, column);
        self.part(row, columns - count);
        self.cells(row)[Column(column)..].rotate_right(count);
        self.erase(row, column, column + count);
    }

    pub(super) fn delete_cells(&mut self, row: usize, column: usize, count: usize) {
        let columns = self.columns();
        let count = count.min(columns - column);
        if column == 0 {
            self.unbind(row);
        }
        self.close(row);
        self.part(row, column);
        self.part(row, column + count);
        self.cells(row)[Column(column)..].rotate_left(count);
        self.erase(row, columns - count, columns);
    }

    /// Clears the screen. What stood on the main one goes into the history first, so that it is not
    /// lost to who scrolls back.
    pub(super) fn clear(&mut self) {
        let rows = self.rows();
        let used = (0..rows)
            .rev()
            .find(|&row| !self.page.grid[line(row)].is_clear())
            .map_or(0, |row| row + 1);
        self.scroll_up(0, rows, used, true, false);
        self.erase_rows(0, rows);
    }

    /// The cell the cursor waits behind ends its row. It was written last, unless rows have moved
    /// under the cursor, or it has been put here.
    pub(super) fn settle(&mut self) {
        if self.pending() {
            let (row, _) = self.place();
            self.close(row);
        }
    }
}

/// The sets of characters, in the order of `( ) * +`.
pub(super) const SETS: [CharsetIndex; 4] = [
    CharsetIndex::G0,
    CharsetIndex::G1,
    CharsetIndex::G2,
    CharsetIndex::G3,
];

/// A row of the screen, counted from 0.
pub(super) fn line(row: usize) -> Line {
    // There are never more than a few thousand.
    Line(row as i32)
}

pub(super) fn row_of(line: Line) -> usize {
    line.0.max(0) as usize
}

pub(super) fn bounded(columns: usize, rows: usize) -> (usize, usize) {
    let columns = columns.clamp(2, MOST_COLUMNS);
    (columns, rows.clamp(1, most_rows(columns)))
}

/// How many rows a screen of this width can have.
pub(super) fn most_rows(columns: usize) -> usize {
    (MOST_CELLS / columns).min(MOST_ROWS)
}

/// Nothing of a row says any more that the next one belongs to it.
pub(super) fn close(cells: &mut Row<Cell>) {
    let last = Column(cells.len() - 1);
    let ends = Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER;
    if cells[last].flags.intersects(ends) {
        cells[last].flags.remove(ends);
    }
}

/// Says whether there was one.
fn part(cells: &mut Row<Cell>, column: usize) -> bool {
    let cut = column > 0
        && column < cells.len()
        && cells[Column(column)]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER);
    if cut {
        for cell in &mut cells[Column(column - 1)..Column(column + 1)] {
            halve(cell);
        }
    }
    cut
}

/// A half of a wide character becomes a blank of the same looks.
pub(super) fn halve(cell: &mut Cell) {
    let runs_on = cell.flags & Flags::WRAPLINE;
    *cell = pen::pen_of(cell);
    cell.flags.insert(runs_on);
}
