//! The screen of a terminal as its program has painted it, kept so that it can be painted again for
//! whoever looks later.
//!
//! It stands on the cells of `alacritty_terminal`. Nothing that a program prints makes it grow
//! beyond its bounds or work for long: the lines above the screen are kept up to a number of bytes,
//! a sequence of which no end comes is held up to 8 KiB, and each sequence changes the cells of a
//! screen about once at most.
//!
//! Images are not kept, and neither are blinking and a line above the text. Terminals that show
//! images move the cursor below them; here it stays where it was.

mod canvas;
mod commands;
mod history;
mod paint;
mod pen;
mod resize;
pub(crate) mod scan;
pub(crate) mod sequence;
mod snapshot;
mod text;
mod width;

use std::fmt;

use alacritty_terminal::term::cell::Cell;

use canvas::{Canvas, OTHERS};
use scan::{Piece, Scan};

/// A screen and the lines that have left it at the top.
pub struct Screen {
    canvas: Canvas,
    /// Finds where sequences end, also when they come in parts.
    scan: Scan,
}

/// Only its size, because what stands on it can be a secret.
impl fmt::Debug for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (cols, rows) = self.size();
        f.debug_struct("Screen")
            .field("cols", &cols)
            .field("rows", &rows)
            .finish_non_exhaustive()
    }
}

impl Screen {
    /// An empty screen of this size that keeps at most `scrollback_bytes` of lines above it.
    ///
    /// A size that no terminal has is brought into bounds: at least 2 columns and 1 row, at most
    /// 4,096 of each and 262,144 cells. [`Screen::size`] says what came of it, and that is the size
    /// to give to the program.
    pub fn new(cols: u16, rows: u16, scrollback_bytes: usize) -> Screen {
        Screen {
            canvas: Canvas::new(usize::from(cols), usize::from(rows), scrollback_bytes),
            scan: Scan::default(),
        }
    }

    /// Takes output of the program. A sequence may be cut anywhere between two calls.
    ///
    /// Behind a [`crate::query::Filter`] the filter does this, with what it lets through.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut input = bytes;
        while let Some(piece) = self.scan.next(&mut input) {
            self.canvas.take(&piece);
        }
    }

    /// Takes what a filter let through of a piece, which most often is all of it. Then nobody has to
    /// look again where it ends. A piece that is not whole may still grow together with the next.
    pub(crate) fn take(&mut self, piece: &Piece<'_>, passed: &[u8]) {
        let whole = match *piece {
            Piece::Plain(bytes) => bytes == passed && scan::whole(bytes) == bytes.len(),
            Piece::Whole(_, bytes) => bytes == passed,
            _ => false,
        };
        if whole && self.scan.is_idle() {
            self.canvas.take(piece);
        } else {
            self.feed(passed);
        }
    }

    /// Changes the size, within the bounds of [`Screen::new`]. On the main screen, lines that are
    /// too long break anew, and the cursor and the saved one stay behind the same character. Rows
    /// that no longer fit go to the lines above, and come back from there when there is room.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.canvas.resize(usize::from(cols), usize::from(rows));
    }

    /// Its size: columns and rows.
    pub fn size(&self) -> (u16, u16) {
        (short(self.canvas.columns()), short(self.canvas.rows()))
    }

    /// Bytes that make an empty terminal of the same size look like this one, with up to `history`
    /// lines above the screen. What the program prints afterwards has the same effect on both.
    ///
    /// A terminal that showed something else before is emptied first, but for the lines that have
    /// left it at the top, and all modes are set anew. There are never more bytes than fit into one
    /// frame (1 MiB). On the rare screen that would need more, such as a very large one with another
    /// colour in every cell, rows lose their colours or stay empty until the program paints them
    /// again.
    pub fn snapshot(&self, history: u32) -> Vec<u8> {
        self.canvas.snapshot(long(history), &self.scan.rest())
    }

    /// What can be read on it, without colours, with up to `history` lines above the screen.
    ///
    /// A long line that the terminal broke comes as one. There are no control characters in it but
    /// line feeds, no invisible ones, and nothing of text that the program has hidden. Blanks at the
    /// end of lines and empty lines at the end are left out.
    pub fn text(&self, history: u32) -> String {
        self.canvas.text(long(history))
    }

    /// The title the program gave its window, without control characters and at most 1,024 bytes.
    pub fn title(&self) -> &str {
        self.canvas.title.as_deref().unwrap_or_default()
    }

    /// Whether the program shows its second screen, as editors do.
    pub fn alt(&self) -> bool {
        self.canvas.main.is_some()
    }

    /// Where the cursor stands: column and row, both from 0.
    pub fn cursor(&self) -> (u16, u16) {
        let (row, column) = self.canvas.place();
        (short(column), short(row))
    }

    /// Whether the program has switched on a mode `ESC [ ? <number> h`, such as 1 for other keys of
    /// the cursor ([`crate::keys::encode_for`]) or 2004 for marks around pasted text.
    pub fn mode(&self, number: u16) -> bool {
        self.mode_state(number).unwrap_or(false)
    }

    /// The same, and `None` for a mode that means nothing to this screen.
    pub(crate) fn mode_state(&self, number: u16) -> Option<bool> {
        let canvas = &self.canvas;
        Some(match number {
            6 => canvas.origin,
            7 => canvas.wraps,
            25 => canvas.cursor_shown,
            47 | 1047 | 1049 => self.alt(),
            66 => canvas.keypad,
            1 | 9 | 1000 | 1002 | 1003 | 1004 | 1005 | 1006 | 1015 | 1016 | 2004 => {
                canvas.modes.get(&number).copied().unwrap_or(false)
            }
            // On in a new terminal: scrolling in the second screen with the wheel.
            1007 => canvas.modes.get(&number).copied().unwrap_or(true),
            // Nothing is shown in parts. The end comes by itself.
            2026 => false,
            _ => return None,
        })
    }

    /// The same for a mode `ESC [ <number> h`.
    pub(crate) fn ansi_mode(&self, number: u16) -> Option<bool> {
        match number {
            4 => Some(self.canvas.insert),
            20 => Some(self.canvas.newline),
            _ => None,
        }
    }

    /// Row and column as the program counts them, from 1.
    pub(crate) fn counted_cursor(&self) -> (usize, usize) {
        let (row, column) = self.canvas.place();
        let first = if self.canvas.origin {
            self.canvas.top
        } else {
            0
        };
        (row - first + 1, column + 1)
    }

    /// The first and the last row between the margins, from 1.
    pub(crate) fn margins(&self) -> (usize, usize) {
        (self.canvas.top + 1, self.canvas.bottom)
    }

    /// The shape of the cursor by its number in `ESC [ <number> SP q`.
    pub(crate) fn cursor_style(&self) -> u16 {
        self.canvas.cursor_style.unwrap_or(0)
    }

    /// The numbers of the looks that text gets now.
    pub(crate) fn looks(&self) -> String {
        let pen: &Cell = &self.canvas.page.grid.cursor.template;
        pen::describe(pen)
    }

    /// What the program asked of a Kitty keyboard.
    pub(crate) fn keyboard(&self) -> u8 {
        let all = &self.canvas.page.keyboards;
        all.last().copied().unwrap_or(0)
    }

    /// What it asked of other keys with Ctrl and the like.
    pub(crate) fn other_keys(&self) -> u16 {
        self.canvas.other_keys.unwrap_or(0)
    }

    /// A colour of the palette that the program has changed.
    pub(crate) fn palette(&self, index: u16) -> Option<[u8; 3]> {
        self.canvas.colors.get(&index).copied()
    }

    /// The same for one of the others, by the number of its sequence: 10 for text, 11 for what is
    /// behind it, 12 for the cursor.
    pub(crate) fn color(&self, number: u16) -> Option<[u8; 3]> {
        self.canvas.colors.get(&(OTHERS + number)).copied()
    }
}

/// Sizes are bounded far below this.
fn short(number: usize) -> u16 {
    u16::try_from(number).unwrap_or(u16::MAX)
}

fn long(number: u32) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX)
}

#[cfg(test)]
pub(crate) mod tests;
