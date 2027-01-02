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
    /// `next` is the row below, and the last line of the history is what stood above.
    pub(super) fn store(
        &mut self,
        cells: &Row<Cell>,
        next: Option<&Row<Cell>>,
        history: &mut History,
    ) {
        history.settle(Some(&cells[Column(0)]));
        self.bytes.clear();
        let next = next.map(|next| &next[Column(0)]);
        let whole = row(
            cells,
            next,
            history.runs_on(),
            LINE,
            &mut self.brush,
            &mut self.bytes,
        );
        self.brush.rinse(&mut self.bytes);
        if !whole {
            self.bytes.clear();
            plain(cells, &mut self.bytes);
        }
        history.push(&self.bytes, cells.len(), runs_on(cells));
        let last = &cells[Column(cells.len() - 1)];
        if whole && next.is_some_and(|next| makes_way(last, next)) {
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
/// bytes.
pub(super) fn row(
    cells: &Row<Cell>,
    next: Option<&Cell>,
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
        if next.is_some_and(|next| makes_way(last, next)) {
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
    for cell in &cells[..end] {
        character(cell, brush, out);
        if out.len() > most {
            return false;
        }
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

/// Writes only the characters of a row, for the few whose looks take too much room.
pub(super) fn plain(cells: &Row<Cell>, out: &mut Vec<u8>) {
    let start = out.len();
    let mut end = start;
    for cell in cells {
        if cell.flags.contains(Flags::HIDDEN) {
            out.push(b' ');
        } else if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            push(cell.c, out);
            if cell.c != ' ' {
                end = out.len();
            }
        }
    }
    out.truncate(end);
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
    last.flags - STYLE - Flags::WRAPLINE == Flags::LEADING_WIDE_CHAR_SPACER
        && last.c == ' '
        && last.zerowidth().is_none_or(<[char]>::is_empty)
        && next.flags.contains(Flags::WIDE_CHAR)
        && alike(last, next)
}
