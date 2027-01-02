//! Writes the cells of a row as bytes that paint them again.

use alacritty_terminal::grid::Row;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, NamedColor};

use super::history::History;
pub(super) use super::pen::Brush;
use super::pen::{STYLE, alike};

/// The most bytes that one line of the history may take. Only one where nearly every character
/// belongs to another link needs more.
const LINE: usize = 64 * 1024;

const PLAIN_GROUND: Color = Color::Named(NamedColor::Background);

/// Puts rows into the history.
#[derive(Default)]
pub(super) struct Keeper {
    brush: Brush,
    bytes: Vec<u8>,
}

impl Keeper {
    /// `next` is the row below, if there is one yet, and the last line of the history is what stood
    /// above.
    pub(super) fn store(
        &mut self,
        cells: &Row<Cell>,
        next: Option<&Row<Cell>>,
        history: &mut History,
    ) {
        history.settle(Some(&cells[Column(0)]));
        self.bytes.clear();
        let last = &cells[Column(cells.len() - 1)];
        // What comes below is asked again when it is there.
        let skips = match next {
            Some(next) => makes_way(last, &next[Column(0)]),
            None => is_skipped(last) && runs_on(cells),
        };
        let whole = row(
            cells,
            skips,
            history.runs_on(),
            LINE,
            &mut self.brush,
            &mut self.bytes,
        );
        self.brush.rinse(&mut self.bytes);
        if !whole {
            self.bytes.clear();
            plain(cells, skips, &mut self.bytes);
        }
        history.push(&self.bytes, cells.len(), runs_on(cells));
        if skips {
            history.leave_out(last.clone());
        }
    }
}

pub(super) fn runs_on(cells: &Row<Cell>) -> bool {
    cells[Column(cells.len() - 1)]
        .flags
        .contains(Flags::WRAPLINE)
}

/// Writes a row with all its looks. Returns `false` and stops if that takes more than `limit`
/// bytes. `skips` says that the last cell makes way for the wide character below.
pub(super) fn row(
    cells: &Row<Cell>,
    skips: bool,
    continued: bool,
    limit: usize,
    brush: &mut Brush,
    out: &mut Vec<u8>,
) -> bool {
    let most = out.len() + limit;
    let cells = &cells[..];
    let last = &cells[cells.len() - 1];
    let mut end = cells.len();
    let mut ground = None;
    if last.flags.contains(Flags::WRAPLINE) {
        // The terminal leaves this cell empty by itself when the wide character comes.
        if skips {
            end -= 1;
        }
    } else if blank(last) {
        let same = |cell: &Cell| blank(cell) && cell.bg == last.bg;
        end = cells
            .iter()
            .rposition(|cell| !same(cell))
            .map_or(0, |at| at + 1);
        if continued {
            // Only a character makes the terminal go on in this row. If the screen moves up for it,
            // the whole row takes the colour behind that character.
            end = end.max(1);
        }
        let changed = last.bg != PLAIN_GROUND || (continued && cells[0].bg != PLAIN_GROUND);
        if changed && end < cells.len() {
            ground = Some(last.bg);
        }
    }
    let mut cells = &cells[..end];
    while let Some((cell, rest)) = cells.split_first() {
        character(cell, brush, out);
        // Most cells look like the one before them and hold a plain character.
        let like = rest.iter().take_while(|next| goes_with(cell, next)).count();
        let (run, rest) = rest.split_at(like);
        out.extend(run.iter().map(|cell| cell.c as u8));
        if out.len() > most {
            return false;
        }
        cells = rest;
    }
    if let Some(ground) = ground {
        brush.dip(&Cell::from(ground), out);
        out.extend_from_slice(b"\x1b[K");
    }
    out.len() <= most
}

/// Writes one cell. The second half of a wide character comes with the first.
pub(super) fn character(cell: &Cell, brush: &mut Brush, out: &mut Vec<u8>) {
    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
        return;
    }
    brush.dip(cell, out);
    push(cell.c, out);
    for &mark in cell.zerowidth().unwrap_or_default() {
        push(mark, out);
    }
}

/// Whether a cell takes one byte behind another, and nothing else.
fn goes_with(cell: &Cell, next: &Cell) -> bool {
    next.c.is_ascii()
        && next.flags == cell.flags
        && next.fg == cell.fg
        && next.bg == cell.bg
        && next.extra.is_none()
        && cell.extra.is_none()
}

/// Writes only the characters of a row, for the few whose looks take too much room.
pub(super) fn plain(cells: &Row<Cell>, skips: bool, out: &mut Vec<u8>) {
    let start = out.len();
    let mut end = start;
    for cell in &cells[..][..cells.len() - usize::from(skips)] {
        if cell.flags.contains(Flags::HIDDEN) {
            out.push(b' ');
        } else if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            push(cell.c, out);
            if cell.c != ' ' {
                end = out.len();
            }
        }
    }
    // Blanks at the end of a row stand in the middle of a line that goes on.
    if !runs_on(cells) {
        out.truncate(end);
    }
}

fn push(c: char, out: &mut Vec<u8>) {
    match u8::try_from(c) {
        Ok(byte) if byte.is_ascii() => out.push(byte),
        _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
    }
}

/// A cell as it is after clearing it, whatever the colour behind it.
fn blank(cell: &Cell) -> bool {
    cell.c == ' '
        && cell.flags.is_empty()
        && cell.fg == Color::Named(NamedColor::Foreground)
        && cell.extra.is_none()
}

/// Whether the last cell of a row is empty because the wide character that is next did not fit.
pub(super) fn makes_way(last: &Cell, next: &Cell) -> bool {
    is_skipped(last) && next.flags.contains(Flags::WIDE_CHAR) && alike(last, next)
}

/// Whether nothing was written there but the mark of such a cell.
fn is_skipped(last: &Cell) -> bool {
    last.flags - STYLE - Flags::WRAPLINE == Flags::LEADING_WIDE_CHAR_SPACER
        && last.c == ' '
        && last.zerowidth().is_none_or(<[char]>::is_empty)
}
