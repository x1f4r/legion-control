//! How many columns a character takes.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Config;
use alacritty_terminal::vte::ansi::Handler;

/// How many characters are remembered.
const KNOWN: usize = 1024;

/// Measures characters on a tiny terminal of its own, and so by the same table as every terminal
/// that is built on `alacritty_terminal`.
pub(super) struct Ruler {
    term: Term<VoidListener>,
    /// Characters measured lately, with their widths in the two lowest bits.
    known: Vec<u32>,
}

struct Small;

impl Dimensions for Small {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        1
    }

    fn columns(&self) -> usize {
        4
    }
}

impl Ruler {
    pub(super) fn new() -> Ruler {
        let config = Config {
            scrolling_history: 0,
            ..Config::default()
        };
        Ruler {
            term: Term::new(config, &Small, VoidListener),
            known: vec![u32::MAX; KNOWN],
        }
    }

    /// 1, 2 for a wide character, or 0 for a mark that belongs to the character before it.
    pub(super) fn width(&mut self, c: char) -> usize {
        let code = u32::from(c);
        let place = &mut self.known[code as usize % KNOWN];
        if *place >> 2 == code {
            return (*place & 3) as usize;
        }
        self.term.carriage_return();
        self.term.input('a');
        self.term.input(c);
        let width = self.term.grid().cursor.point.column.0.saturating_sub(1);
        *place = code << 2 | (width as u32 & 3);
        width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_are_measured() {
        let mut ruler = Ruler::new();
        for _ in 0..2 {
            for (c, width) in [
                ('a', 1),
                ('é', 1),
                ('\u{301}', 0),
                ('\u{200d}', 0),
                ('世', 2),
                ('😀', 2),
                ('│', 1),
                ('\u{fffd}', 1),
            ] {
                assert_eq!(ruler.width(c), width, "{c:?}");
            }
        }
    }
}
