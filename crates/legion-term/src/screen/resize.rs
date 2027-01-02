//! Changes the size, and brings rows back from the history.

use std::cmp::Ordering;

use alacritty_terminal::grid::{Cursor, Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::Color;

use super::canvas::{Canvas, TAB, bounded, close, halve, line, row_of};
use super::history::{self, History};
use super::paint::Keeper;
use super::pen::pen_of;
use super::scan::Scan;

impl Canvas {
    /// Changes the size. Of the main screen, long lines break anew, and what no longer fits goes
    /// into the history, or comes back from it. Programs repaint the second one.
    pub(super) fn resize(&mut self, columns: usize, rows: usize) {
        let (columns, rows) = bounded(columns, rows);
        if (columns, rows) == (self.columns(), self.rows()) {
            return;
        }
        self.last = None;
        self.spare = None;
        if let Some(main) = &mut self.main {
            resize_second(&mut self.page.grid, columns, rows);
            resize_main(&mut main.grid, &mut self.history, columns, rows);
        } else {
            resize_main(&mut self.page.grid, &mut self.history, columns, rows);
        }
        (self.top, self.bottom) = (0, rows);
        let cleared = self.tabs_cleared;
        let before = self.tabs.len();
        self.tabs.truncate(columns);
        self.tabs
            .extend((before..columns).map(|column| !cleared && column % TAB == 0));
        self.settle();
    }
}

/// Changes the size of the main screen.
fn resize_main(grid: &mut Grid<Cell>, history: &mut History, columns: usize, rows: usize) {
    if columns != grid.columns() {
        // What is left of it in the history breaks elsewhere from now on.
        history.close();
        mend(grid);
        let height = grid.screen_lines();
        // Every row may become several ones. They are taken out at once.
        grid.update_history(height * grid.columns());
        grid.resize::<Color>(true, height, columns);
        mend(grid);
        let mut keeper = Keeper::default();
        for above in (1..=grid.history_size()).rev() {
            let row = Line(-(above as i32));
            keeper.store(&grid[row], Some(&grid[row + 1i32]), history);
        }
        grid.update_history(0);
        grid.truncate();
    }
    let missing = rows.saturating_sub(grid.screen_lines());
    let above = take_back(history, &grid[Line(0)], missing);
    let mut keeper = Keeper::default();
    set_rows(grid, above, rows, |cells, next| {
        keeper.store(cells, Some(next), history);
    });
    grid.saved_cursor.input_needs_wrap = false;
}

/// Takes the last rows of the history, at most this many, which come back above the row `below`.
/// They are in the order of the screen.
fn take_back(history: &mut History, below: &Row<Cell>, most: usize) -> Vec<Row<Cell>> {
    // From the bottom up, as they are taken.
    let mut taken: Vec<Row<Cell>> = Vec::new();
    if most == 0 || history.len() == 0 {
        return taken;
    }
    let mut replay = Replay::new(below.len());
    while taken.len() < most {
        history.settle(Some(&taken.last().unwrap_or(below)[Column(0)]));
        let Some(line) = history.pop() else {
            break;
        };
        for mut cells in replay.rows(&line).into_iter().rev() {
            make_room(&mut cells, &taken.last().unwrap_or(below)[Column(0)]);
            taken.push(cells);
        }
    }
    // A line from a wider screen can bring more than there is room for.
    let mut keeper = Keeper::default();
    while taken.len() > most
        && let Some(cells) = taken.pop()
    {
        keeper.store(&cells, Some(taken.last().unwrap_or(below)), history);
    }
    // What is the last line now has the screen below it, with the same rules as any other.
    let last = history.last(1, usize::MAX).next();
    if let Some(line) = last.map(|line| (line.width, replay.rows(&line).pop())) {
        if line.0 != below.len() {
            history.close();
        } else if let Some(mut cells) = line.1 {
            make_room(&mut cells, &taken.last().unwrap_or(below)[Column(0)]);
            let last = &cells[Column(cells.len() - 1)];
            if last.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                history.leave_out(last.clone());
            }
        }
    }
    taken.reverse();
    taken
}

/// Changes the size of the second screen.
fn resize_second(grid: &mut Grid<Cell>, columns: usize, rows: usize) {
    if columns != grid.columns() {
        let wider = columns > grid.columns();
        let height = grid.screen_lines();
        grid.resize::<Color>(false, height, columns);
        mend(grid);
        if std::mem::take(&mut grid.cursor.input_needs_wrap) && wider {
            grid.cursor.point.column += 1;
        }
    }
    set_rows(grid, Vec::new(), rows, |_, _| {});
    grid.saved_cursor.input_needs_wrap = false;
}

/// Changes the number of rows. `above` come in at the top. If there are too many, those above the
/// cursor go to `leave`, and then those at the bottom are dropped.
///
/// A new grid is made for it, because the old one would put aside room for a thousand rows.
fn set_rows(
    grid: &mut Grid<Cell>,
    above: Vec<Row<Cell>>,
    rows: usize,
    mut leave: impl FnMut(&Row<Cell>, &Row<Cell>),
) {
    let (height, columns) = (grid.screen_lines(), grid.columns());
    if height == rows {
        return;
    }
    let gone = (row_of(grid.cursor.point.line) + 1).saturating_sub(rows);
    for row in 0..gone {
        leave(&grid[line(row)], &grid[line(row + 1)]);
    }
    let mut fresh = Grid::new(rows, columns, 0);
    let come = above.len();
    for (row, cells) in above.into_iter().enumerate() {
        fresh[line(row)] = cells;
    }
    for row in gone..height.min(rows + gone - come) {
        std::mem::swap(&mut fresh[line(row - gone + come)], &mut grid[line(row)]);
    }
    close(&mut fresh[line(rows - 1)]);
    let moved = |mut cursor: Cursor<Cell>| {
        let row = (row_of(cursor.point.line) + come).saturating_sub(gone);
        cursor.point.line = line(row.min(rows - 1));
        cursor
    };
    fresh.cursor = moved(std::mem::take(&mut grid.cursor));
    fresh.saved_cursor = moved(std::mem::take(&mut grid.saved_cursor));
    *grid = fresh;
}

/// Brings the flags of all rows in order, which depend on the cells beside them: a new width can
/// cut a wide character in half, or leave a flag behind in the middle of a row.
fn mend(grid: &mut Grid<Cell>) {
    let last = grid.columns() - 1;
    let first = -(grid.history_size() as i32);
    let end = grid.screen_lines() as i32;
    for row in first..end {
        let next = (row + 1 < end).then(|| grid[Line(row + 1)][Column(0)].clone());
        let cells = &mut grid[Line(row)];
        let mut wide = false;
        for column in 0..=last {
            let flags = cells[Column(column)].flags;
            let spacer = flags.contains(Flags::WIDE_CHAR_SPACER);
            if wide && !spacer {
                halve(&mut cells[Column(column - 1)]);
            }
            let broken = spacer && !wide;
            wide = flags.contains(Flags::WIDE_CHAR);
            if broken || (wide && column == last) {
                halve(&mut cells[Column(column)]);
            }
            if column < last && flags.intersects(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                cells[Column(column)]
                    .flags
                    .remove(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER);
            }
        }
        match next {
            None => close(cells),
            Some(next) => make_room(cells, &next),
        }
        // A row knows up to which cell it was written since it was last cleared, and compares only
        // its last cell with the new colour when it is cleared again. A wider one has new cells at
        // its end that say nothing of the old ones, so all of it counts as written.
        let _ = &mut cells[Column(last)];
    }
}

/// A last cell that is marked as left empty for a wide character below gets the looks of that
/// character, as a terminal gives them. If there is none, it loses the mark.
fn make_room(cells: &mut Row<Cell>, next: &Cell) {
    const MARK: Flags = Flags::LEADING_WIDE_CHAR_SPACER;
    let last = Column(cells.len() - 1);
    let last = &mut cells[last];
    if last.flags.contains(MARK) {
        last.flags.remove(MARK);
        if last.flags.contains(Flags::WRAPLINE) && next.flags.contains(Flags::WIDE_CHAR) {
            *last = pen_of(next);
            last.flags.insert(MARK | Flags::WRAPLINE);
        }
    }
}

/// Turns lines of the history into cells again.
pub(super) struct Replay(Canvas);

impl Replay {
    /// For rows of this width.
    pub(super) fn new(columns: usize) -> Replay {
        Replay(Canvas::new(columns, 1, 0))
    }

    pub(super) fn columns(&self) -> usize {
        self.0.columns()
    }

    /// The rows of a line: one, or as many as a line from a wider screen takes.
    pub(super) fn rows(&mut self, line: &history::Line<'_>) -> Vec<Row<Cell>> {
        let columns = self.columns();
        let most = match line.width.cmp(&columns) {
            Ordering::Greater => line.width.div_ceil(columns - 1) + 1,
            _ => 1,
        };
        if self.0.rows() != most {
            self.0 = Canvas::new(columns, most, 0);
        }
        let mut scan = Scan::default();
        let mut input = &line.bytes[..];
        while let Some(piece) = scan.next(&mut input) {
            self.0.take(&piece);
        }
        let (row, _) = self.0.place();
        let full = self.0.pending();
        self.0.go(0, 0);
        let mut rows: Vec<Row<Cell>> = (0..=row)
            .map(|row| std::mem::replace(self.0.cells(row), Row::new(columns)))
            .collect();
        // On a screen of another width it ends elsewhere.
        if line.runs_on
            && line.width == columns
            && let Some(cells) = rows.last_mut()
        {
            let last = &mut cells[Column(columns - 1)];
            last.flags.insert(Flags::WRAPLINE);
            last.flags.set(Flags::LEADING_WIDE_CHAR_SPACER, !full);
        }
        rows
    }
}
