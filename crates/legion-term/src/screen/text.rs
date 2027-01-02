//! What can be read on the screen, for those who read no colours.

use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags};

use super::canvas::{Canvas, line as line_of};
use super::paint;
use super::resize::Replay;

/// Collects rows as lines.
#[derive(Default)]
struct Lines {
    all: String,
    /// Where the line begins that the next row belongs to.
    start: usize,
}

impl Lines {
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
            let mut replay = Replay::new(self.columns());
            let mut all = self.history.last(lines, usize::MAX);
            if let Some(line) = all.last_mut() {
                let next = &self.page.grid[line_of(0)][Column(0)];
                line.bytes.extend(self.history.missing(Some(next)));
            }
            for line in all {
                if line.width != replay.columns() {
                    replay = Replay::new(line.width);
                }
                for cells in replay.rows(&line) {
                    text.add(&cells, line.runs_on);
                }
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
