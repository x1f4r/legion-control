//! Changes the size, and brings rows back from the history.

use std::cmp::Ordering;
use std::mem::{replace, take};

use alacritty_terminal::grid::{Cursor, Dimensions, Grid, GridCell, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::Color;

use super::canvas::{Canvas, TAB, bounded, close, halve, line, most_rows, row_of};
use super::history::{self, History};
use super::paint::{Keeper, runs_on};
use super::pen::pen_of;
use super::scan::Scan;

/// The mark of a last cell that was left empty because the wide character below did not fit.
const MARK: Flags = Flags::LEADING_WIDE_CHAR_SPACER;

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
        // The height changes afterwards. Until then there is no more than the largest screen has.
        let most = grid.screen_lines().min(most_rows(columns)).max(rows);
        break_anew(grid, history, columns, most);
    }
    let missing = rows.saturating_sub(grid.screen_lines());
    let above = take_back(history, &grid[Line(0)], missing);
    let mut keeper = Keeper::default();
    set_rows(grid, above, rows, |cells, next| {
        keeper.store(cells, Some(next), history);
    });
}

/// Breaks the lines of the main screen anew for another width, which can make more rows of them. At
/// most `most` rows stay: empty ones below the cursor go first, and then those at the top go into
/// the history. A cursor that was in one of them comes to stand in the first row that stays.
///
/// The library can do this, too. But it loses count of the cells before the cursor where a wide
/// character does not fit into a row, and then the next text is written over the last one.
fn break_anew(grid: &mut Grid<Cell>, history: &mut History, columns: usize, most: usize) {
    // What is left of it in the history breaks elsewhere from now on.
    history.close();
    let height = grid.screen_lines();
    let mut stands = [&mut grid.cursor, &mut grid.saved_cursor].map(|cursor| Stand {
        row: row_of(cursor.point.line),
        cursor: take(cursor),
        before: None,
    });
    // Only as long as what is in them, until each gets its place: there can be far more cells in so
    // many rows of the new width than on any screen.
    let mut rows = Vec::with_capacity(height);
    // The cells of a line that may take several rows.
    let mut cells = Vec::new();
    for row in 0..height {
        for stand in &mut stands {
            if stand.row == row {
                let waits = usize::from(stand.cursor.input_needs_wrap);
                stand.before = Some(cells.len() + stand.cursor.point.column.0 + waits);
            }
        }
        let old = &mut grid[line(row)];
        let goes_on = runs_on(old) && row + 1 < height;
        let mut end = old.len();
        if old[Column(end - 1)].flags.contains(MARK) {
            // It is no part of the line, unless the next text comes there.
            let last = cells.len() + end - 1;
            end -= usize::from(stands[0].before != Some(last));
        }
        close(old);
        cells.extend(old[..Column(end)].iter_mut().map(take));
        if goes_on {
            continue;
        }
        let used = cells.iter().rposition(|cell: &Cell| !cell.is_empty());
        // Blanks before the cursor count, as if the program had printed them.
        let used = used.map_or(0, |at| at + 1);
        cells.truncate(used.max(stands[0].before.unwrap_or(0)));
        lay(&mut cells, columns, &mut rows, &mut stands);
    }

    let [cursor, saved] = stands.map(|stand| stand.cursor);
    let shown = row_of(cursor.point.line);
    let is_empty = |cells: &Vec<Cell>| cells.iter().all(GridCell::is_empty);
    while rows.len() > most.max(shown + 1) && rows.last().is_some_and(is_empty) {
        rows.pop();
    }
    let gone = rows.len().saturating_sub(most);
    let count = rows.len().max(height).min(most);
    let all = rows.into_iter().map(|mut cells| {
        let used = cells.len();
        cells.reserve_exact(columns - used);
        let mut row = Row::from_vec(cells, used);
        row.grow(columns);
        row
    });
    let mut all = all.peekable();
    let mut keeper = Keeper::default();
    for _ in 0..gone {
        if let Some(cells) = all.next() {
            keeper.store(&cells, all.peek(), history);
        }
    }
    *grid = grid_of(all, (columns, count), [cursor, saved], (0, gone));
}

/// A cursor that gets a new place.
struct Stand {
    cursor: Cursor<Cell>,
    /// The row that it was in.
    row: usize,
    /// How many cells of the line stand before it, as soon as its row has come.
    before: Option<usize>,
}

impl Stand {
    /// Puts the cursor there. Behind the last column it waits.
    fn put(&mut self, row: usize, column: usize, columns: usize) {
        self.cursor.point.line = line(row);
        self.cursor.point.column = Column(column.min(columns - 1));
        self.cursor.input_needs_wrap = column == columns;
    }
}

/// Lays the cells of one line out in rows, and the cursors with them.
fn lay(cells: &mut Vec<Cell>, columns: usize, rows: &mut Vec<Vec<Cell>>, stands: &mut [Stand]) {
    let count = cells.len();
    let mut row = Vec::with_capacity(count.min(columns));
    for (at, cell) in cells.drain(..).enumerate() {
        let width = 1 + usize::from(cell.flags.contains(Flags::WIDE_CHAR));
        if row.len() + width > columns {
            if row.len() < columns {
                // Left empty, with the looks of the character, as a terminal does it.
                let mut skipped = pen_of(&cell);
                skipped.flags.insert(MARK);
                row.push(skipped);
            }
            row[columns - 1].flags.insert(Flags::WRAPLINE);
            let next = Vec::with_capacity((count - at).min(columns));
            rows.push(replace(&mut row, next));
        }
        for stand in &mut *stands {
            if stand.before == Some(at) {
                stand.put(rows.len(), row.len(), columns);
            }
        }
        row.push(cell);
    }
    for stand in stands {
        if let Some(before) = stand.before.take()
            && before >= count
        {
            stand.put(rows.len(), row.len() + before - count, columns);
        }
    }
    rows.push(row);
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
    if rows < grid.screen_lines() {
        // First, or else there could be far too many cells in between.
        set_rows(grid, Vec::new(), rows, |_, _| {});
    }
    if columns != grid.columns() {
        let wider = columns > grid.columns();
        let height = grid.screen_lines();
        grid.resize::<Color>(false, height, columns);
        mend(grid);
        if take(&mut grid.cursor.input_needs_wrap) && wider {
            grid.cursor.point.column += 1;
        }
    }
    set_rows(grid, Vec::new(), rows, |_, _| {});
    grid.saved_cursor.input_needs_wrap = false;
}

/// Changes the number of rows. `above` come in at the top. If there are too many, those above the
/// cursor go to `leave`, and then those at the bottom are dropped.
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
    let come = above.len();
    let cursors = [take(&mut grid.cursor), take(&mut grid.saved_cursor)];
    let old = (gone..height).map(|row| take(&mut grid[line(row)]));
    let all = above.into_iter().chain(old);
    *grid = grid_of(all, (columns, rows), cursors, (come, gone));
}

/// A grid of this size with as many of these rows as it has room for. `come` rows are new above those
/// that the cursors were in, and `gone` have left.
///
/// A new one is made for it, because the old one would put aside room for a thousand rows.
fn grid_of(
    rows: impl Iterator<Item = Row<Cell>>,
    (columns, count): (usize, usize),
    cursors: [Cursor<Cell>; 2],
    (come, gone): (usize, usize),
) -> Grid<Cell> {
    let mut grid = Grid::new(count, columns, 0);
    for (row, cells) in rows.take(count).enumerate() {
        grid[line(row)] = cells;
    }
    close(&mut grid[line(count - 1)]);
    [grid.cursor, grid.saved_cursor] = cursors.map(|mut cursor| {
        let row = row_of(cursor.point.line) + come;
        let kept = row.clamp(gone, gone + count - 1);
        cursor.point.line = line(kept - gone);
        // It is in another row now, where it waits for nothing.
        cursor.input_needs_wrap &= kept == row;
        cursor
    });
    grid
}

/// Brings the flags of all rows in order, which depend on the cells beside them: a new width can
/// cut a wide character in half, or leave a flag behind in the middle of a row.
fn mend(grid: &mut Grid<Cell>) {
    let last = grid.columns() - 1;
    let end = grid.screen_lines();
    for row in 0..end {
        let next = (row + 1 < end).then(|| grid[line(row + 1)][Column(0)].clone());
        let cells = &mut grid[line(row)];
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
            .map(|row| replace(self.0.cells(row), Row::new(columns)))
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
