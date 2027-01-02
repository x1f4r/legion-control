//! What can be read on the screen, for those who read no colours.

use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags};

use super::canvas::{Canvas, line as line_of};
use super::history::Line;
use super::paint;
use super::pen;
use super::scan::{Kind, Piece, Scan};
use super::sequence::Csi;
use super::width::Ruler;

/// Collects rows as lines.
#[derive(Default)]
struct Lines {
    all: String,
    /// Where the line begins that the next row belongs to.
    start: usize,
}

impl Lines {
    /// A line of the history. It is read from the bytes that paint it, since there can be very many
    /// and most are short or empty.
    fn add_past(&mut self, line: &Line<'_>, ruler: &mut Option<Ruler>) {
        let bytes = &line.bytes[..];
        if bytes.iter().all(|byte| (b' '..0x7f).contains(byte)) {
            self.all.push_str(&String::from_utf8_lossy(bytes));
            return self.end(line.runs_on);
        }
        let mut pen = Cell::default();
        let mut scan = Scan::default();
        let mut input = bytes;
        while let Some(piece) = scan.next(&mut input) {
            match piece {
                Piece::Plain(text) if pen.flags.contains(Flags::HIDDEN) => {
                    let ruler = ruler.get_or_insert_with(Ruler::new);
                    for c in String::from_utf8_lossy(text).chars() {
                        let width = ruler.width(c);
                        self.all.extend(std::iter::repeat_n(' ', width));
                    }
                }
                Piece::Plain(text) => {
                    let text = String::from_utf8_lossy(text);
                    self.all.extend(text.chars().filter(|c| !unseen(*c)));
                }
                Piece::Whole(Kind::Csi, raw) if raw.ends_with(b"m") => {
                    pen::apply(&mut pen, &Csi::read(raw));
                }
                _ => {}
            }
        }
        self.end(line.runs_on);
    }

    fn add(&mut self, cells: &Row<Cell>, runs_on: bool) {
        for cell in cells {
            if cell.flags.contains(Flags::HIDDEN) {
                self.all.push(' ');
                continue;
            }
            let nothing = match runs_on {
                true => Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER,
                false => Flags::WIDE_CHAR_SPACER,
            };
            if cell.flags.intersects(nothing) {
                continue;
            }
            let marks = cell.zerowidth().unwrap_or_default();
            let seen = std::iter::once(&cell.c)
                .chain(marks)
                .filter(|c| !unseen(**c));
            self.all.extend(seen);
        }
        self.end(runs_on);
    }

    fn end(&mut self, runs_on: bool) {
        if !runs_on {
            let length = self.all[self.start..].trim_end_matches(' ').len();
            self.all.truncate(self.start + length);
            self.all.push('\n');
            self.start = self.all.len();
        }
    }
}

/// Characters that take no room and that a person does not see: marks for the direction of text,
/// for a place where it may break, and the tags that can hide a whole message. Those that join
/// letters or emoji belong to the text.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

impl Canvas {
    /// The text of the screen that is shown, with up to `lines` lines of the history above the main
    /// one. A line that was broken only because it is long comes as one.
    pub(super) fn text(&self, lines: usize) -> String {
        let mut text = Lines::default();
        if self.main.is_none() && lines > 0 {
            let next = &self.page.grid[line_of(0)][Column(0)];
            let missing = self.history.missing(Some(next));
            let mut ruler = None;
            for line in self.history.last(lines, usize::MAX).ending(missing) {
                text.add_past(&line, &mut ruler);
            }
        }
        for row in 0..self.page.grid.screen_lines() {
            let cells = &self.page.grid[line_of(row)];
            text.add(cells, paint::runs_on(cells));
        }
        text.all.truncate(text.all.trim_end_matches('\n').len());
        text.all
    }
}

#[cfg(test)]
mod tests {
    use super::super::Screen;
    use super::super::resize::Replay;
    use super::super::tests::{Chance, EDITS, LINKS, LOOKS, PLAIN, WIDE, output};
    use super::*;

    /// It is the same as what stands in the cells that the bytes paint.
    #[test]
    fn the_text_of_a_line_above_the_screen_is_what_stood_in_its_cells() {
        let kinds: [&[&str]; 8] = [
            &PLAIN,
            &PLAIN,
            &WIDE,
            &LOOKS,
            &LINKS,
            &EDITS,
            &[
                "\x1b[8m",
                "\x1b[8mab 世",
                "\x1b[28m",
                "\u{200b}",
                "\u{202e}",
            ],
            &["\r\n\n\n", "   \r\n", "\x1b[44m\x1b[K\x1b[m\r\n"],
        ];
        for seed in 0..3000 {
            let mut chance = Chance::new(seed + 6_000_000);
            let size = [(2, 1), (5, 1), (7, 3), (20, 2)][chance.below(4)];
            let length = 20 + chance.below(200);
            let bytes = output(&mut chance, length, &kinds);
            let mut screen = Screen::new(size.0, size.1, 1 << 20);
            screen.feed(&bytes);
            let history = &screen.canvas.history;
            let (mut read, mut painted) = (Lines::default(), Lines::default());
            let mut ruler = None;
            for line in history.last(usize::MAX, usize::MAX) {
                read.add_past(&line, &mut ruler);
                for cells in Replay::new(line.width).rows(&line) {
                    painted.add(&cells, line.runs_on);
                }
            }
            let what = format!("seed {seed}, {size:?}, {}", bytes.escape_ascii());
            assert_eq!(read.all, painted.all, "{what}");
        }
    }
}
