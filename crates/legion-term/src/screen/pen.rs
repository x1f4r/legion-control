//! Colours and styles of text: read from the sequences that set them, and written as such.

use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

use super::sequence::Csi;

/// What of the flags of a cell is its looks. The others say what it is a part of.
pub(super) const STYLE: Flags = Flags::BOLD
    .union(Flags::DIM)
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::INVERSE)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

/// Each style, what switches it on, and what switches it off.
const STYLES: [(Flags, &str, &str); 11] = [
    (Flags::BOLD, "1", "22"),
    (Flags::DIM, "2", "22"),
    (Flags::ITALIC, "3", "23"),
    (Flags::UNDERLINE, "4", "24"),
    (Flags::DOUBLE_UNDERLINE, "4:2", "24"),
    (Flags::UNDERCURL, "4:3", "24"),
    (Flags::DOTTED_UNDERLINE, "4:4", "24"),
    (Flags::DASHED_UNDERLINE, "4:5", "24"),
    (Flags::INVERSE, "7", "27"),
    (Flags::HIDDEN, "8", "28"),
    (Flags::STRIKEOUT, "9", "29"),
];

/// The eight colours and their bright versions, in the order of their numbers.
const NAMED: [NamedColor; 16] = [
    NamedColor::Black,
    NamedColor::Red,
    NamedColor::Green,
    NamedColor::Yellow,
    NamedColor::Blue,
    NamedColor::Magenta,
    NamedColor::Cyan,
    NamedColor::White,
    NamedColor::BrightBlack,
    NamedColor::BrightRed,
    NamedColor::BrightGreen,
    NamedColor::BrightYellow,
    NamedColor::BrightBlue,
    NamedColor::BrightMagenta,
    NamedColor::BrightCyan,
    NamedColor::BrightWhite,
];

const PLAIN_TEXT: Color = Color::Named(NamedColor::Foreground);
const PLAIN_GROUND: Color = Color::Named(NamedColor::Background);

/// Changes a pen as a sequence `ESC [ ... m` says. A link is none of its business.
pub(super) fn apply(pen: &mut Cell, csi: &Csi) {
    let mut groups = csi.groups();
    while let Some(group) = groups.next() {
        let underline = |pen: &mut Cell, style: Flags| {
            pen.flags.remove(Flags::ALL_UNDERLINES);
            pen.flags.insert(style);
        };
        match *group {
            [0] => {
                (pen.fg, pen.bg) = (PLAIN_TEXT, PLAIN_GROUND);
                pen.flags.remove(STYLE);
                pen.set_underline_color(None);
            }
            [4, 0] | [24] => underline(pen, Flags::empty()),
            [4, 2] | [21] => underline(pen, Flags::DOUBLE_UNDERLINE),
            [4, 3] => underline(pen, Flags::UNDERCURL),
            [4, 4] => underline(pen, Flags::DOTTED_UNDERLINE),
            [4, 5] => underline(pen, Flags::DASHED_UNDERLINE),
            [4, ..] => underline(pen, Flags::UNDERLINE),
            [1] => pen.flags.insert(Flags::BOLD),
            [2] => pen.flags.insert(Flags::DIM),
            [3] => pen.flags.insert(Flags::ITALIC),
            [7] => pen.flags.insert(Flags::INVERSE),
            [8] => pen.flags.insert(Flags::HIDDEN),
            [9] => pen.flags.insert(Flags::STRIKEOUT),
            [22] => pen.flags.remove(Flags::BOLD | Flags::DIM),
            [23] => pen.flags.remove(Flags::ITALIC),
            [27] => pen.flags.remove(Flags::INVERSE),
            [28] => pen.flags.remove(Flags::HIDDEN),
            [29] => pen.flags.remove(Flags::STRIKEOUT),
            [color @ (30..=37 | 90..=97)] => pen.fg = named(color % 30, color >= 90),
            [39] => pen.fg = PLAIN_TEXT,
            [color @ (40..=47 | 100..=107)] => pen.bg = named(color % 10, color >= 100),
            [49] => pen.bg = PLAIN_GROUND,
            [59] => pen.set_underline_color(None),
            [which @ (38 | 48 | 58), ref below @ ..] => {
                let color = match *below {
                    // The older form spreads the colour over the numbers that follow.
                    [] => color(&mut groups.by_ref().map(|group| group[0])),
                    // The form of the standard has a place for a colour space, which many leave out.
                    [2, _, red, green, blue, ..] => color(&mut [2, red, green, blue].into_iter()),
                    _ => color(&mut below.iter().copied()),
                };
                match (which, color) {
                    (_, None) => {}
                    (38, Some(color)) => pen.fg = color,
                    (48, Some(color)) => pen.bg = color,
                    (_, color) => pen.set_underline_color(color),
                }
            }
            _ => {}
        }
    }
}

fn named(number: u16, bright: bool) -> Color {
    let number = usize::from(number) + if bright { 8 } else { 0 };
    NAMED
        .get(number)
        .map_or(PLAIN_TEXT, |&name| Color::Named(name))
}

fn color(numbers: &mut dyn Iterator<Item = u16>) -> Option<Color> {
    let mut part = || u8::try_from(numbers.next()?).ok();
    match part()? {
        2 => Some(Color::Spec(Rgb {
            r: part()?,
            g: part()?,
            b: part()?,
        })),
        5 => Some(Color::Indexed(part()?)),
        _ => None,
    }
}

/// Whether two cells look the same, apart from the characters in them.
pub(super) fn alike(one: &Cell, other: &Cell) -> bool {
    one.fg == other.fg
        && one.bg == other.bg
        && one.flags & STYLE == other.flags & STYLE
        && match (&one.extra, &other.extra) {
            (None, None) => true,
            // Cells written with the same pen share what belongs to it.
            (Some(one), Some(other)) if std::sync::Arc::ptr_eq(one, other) => true,
            _ => {
                one.underline_color() == other.underline_color()
                    && one.hyperlink() == other.hyperlink()
            }
        }
}

/// Writes text with its looks, and no more sequences than it takes.
#[derive(Default)]
pub(super) struct Brush {
    pen: Cell,
    codes: String,
}

impl Brush {
    /// From now on, text looks like this cell.
    pub(super) fn dip(&mut self, cell: &Cell, out: &mut Vec<u8>) {
        if alike(&self.pen, cell) {
            return;
        }
        let pen = pen_of(cell);
        if pen.hyperlink() != self.pen.hyperlink() {
            write_link(pen.hyperlink().as_ref(), out);
        }
        self.codes.clear();
        changes(&self.pen, &pen, &mut self.codes);
        // Often it takes less to start over. Only then, and if nothing is left, the sequence is
        // one without numbers.
        let bare = Cell::default();
        let kept = self.codes.len();
        changes(&bare, &pen, &mut self.codes);
        let fresh = self.codes.len() - kept;
        if kept > 0 {
            out.extend_from_slice(b"\x1b[");
            if kept > fresh + 2 || fresh == 0 {
                if fresh > 0 {
                    out.extend_from_slice(b"0;");
                }
                out.extend_from_slice(&self.codes.as_bytes()[kept..]);
            } else {
                out.extend_from_slice(&self.codes.as_bytes()[..kept]);
            }
            // Each code brought a separator, and the last one becomes the end.
            if out.last() == Some(&b';') {
                out.pop();
            }
            out.push(b'm');
        }
        self.pen = pen;
    }

    /// Back to plain text.
    pub(super) fn rinse(&mut self, out: &mut Vec<u8>) {
        self.dip(&Cell::default(), out);
    }
}

/// Only the looks of a cell.
pub(super) fn pen_of(cell: &Cell) -> Cell {
    let mut pen = Cell {
        fg: cell.fg,
        bg: cell.bg,
        flags: cell.flags & STYLE,
        ..Cell::default()
    };
    pen.set_underline_color(cell.underline_color());
    pen.set_hyperlink(cell.hyperlink());
    pen
}

/// The numbers of a sequence `ESC [ ... m` that makes a plain pen this one, as a program may ask
/// for them.
pub(super) fn describe(pen: &Cell) -> String {
    let mut codes = "0;".to_string();
    changes(&Cell::default(), pen, &mut codes);
    codes.pop();
    codes
}

/// The numbers that lead from one pen to another, each with a `;` behind it.
fn changes(from: &Cell, to: &Cell, codes: &mut String) {
    let mut code = |code: &str| {
        codes.push_str(code);
        codes.push(';');
    };
    let mut left = from.flags & STYLE;
    let mut last = "";
    for (flag, _, off) in STYLES {
        if left.contains(flag) && !to.flags.contains(flag) && last != off {
            code(off);
            last = off;
            // Some are switched off together.
            for (other, _, same) in STYLES {
                if same == off {
                    left.remove(other);
                }
            }
        }
    }
    for (flag, on, _) in STYLES {
        if to.flags.contains(flag) && !left.contains(flag) {
            code(on);
        }
    }
    if from.fg != to.fg {
        write_color(to.fg, 30, &mut code);
    }
    if from.bg != to.bg {
        write_color(to.bg, 40, &mut code);
    }
    let (old, new) = (from.underline_color(), to.underline_color());
    if old != new {
        match new {
            // With colons, whoever does not know it can pass over it as a whole.
            Some(Color::Spec(Rgb { r, g, b })) => code(&format!("58:2::{r}:{g}:{b}")),
            Some(Color::Indexed(index)) => code(&format!("58:5:{index}")),
            _ => code("59"),
        }
    }
}

fn write_color(color: Color, base: usize, code: &mut impl FnMut(&str)) {
    match color {
        Color::Spec(Rgb { r, g, b }) => code(&format!("{};2;{r};{g};{b}", base + 8)),
        Color::Indexed(index) => code(&format!("{};5;{index}", base + 8)),
        Color::Named(name) => match NAMED.iter().position(|&other| other == name) {
            Some(number @ 0..8) => code(&(base + number).to_string()),
            Some(number) => code(&(base + 52 + number).to_string()),
            None => code(&(base + 9).to_string()),
        },
    }
}

fn write_link(link: Option<&Hyperlink>, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]8;");
    if let Some(link) = link {
        if !link.id().is_empty() {
            out.extend_from_slice(b"id=");
            out.extend_from_slice(link.id().as_bytes());
        }
        out.push(b';');
        out.extend_from_slice(link.uri().as_bytes());
    } else {
        out.push(b';');
    }
    out.extend_from_slice(b"\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pen(codes: &str) -> Cell {
        let mut pen = Cell::default();
        apply(&mut pen, &Csi::read(format!("\x1b[{codes}m").as_bytes()));
        pen
    }

    #[test]
    fn every_look_is_read() {
        for (codes, wanted) in [
            ("1;2;3;7;8;9", "0;1;2;3;7;8;9"),
            ("1;22", "0"),
            ("4;4:3", "0;4:3"),
            ("21", "0;4:2"),
            ("4:3;24", "0"),
            ("4:0", "0"),
            ("30;47", "0;30;47"),
            ("37;40", "0;37;40"),
            ("90;107", "0;90;107"),
            ("97;100", "0;97;100"),
            ("31;39;41;49", "0"),
            ("38;5;1;48;5;255", "0;38;5;1;48;5;255"),
            ("38;2;1;2;3;1", "0;1;38;2;1;2;3"),
            ("38:2:1:2:3", "0;38;2;1;2;3"),
            ("48:2::1:2:3", "0;48;2;1;2;3"),
            ("38:5:7", "0;38;5;7"),
            ("58;2;1;2;3", "0;58:2::1:2:3"),
            ("58:5:9;4:5", "0;4:5;58:5:9"),
            ("58:5:9;59", "0"),
            ("38;5;256", "0"),
            ("1;31;m", "0"),
            ("1;999;5;6;53", "0;1"),
        ] {
            assert_eq!(describe(&pen(codes)), wanted, "for {codes}");
        }
    }

    #[test]
    fn any_pen_leads_to_any_other() {
        let some = [
            "0",
            "1",
            "2",
            "1;2",
            "3;4",
            "4:2",
            "4:3",
            "4:4",
            "4:5",
            "1;7;31",
            "8;9",
            "32;44",
            "91;102",
            "38;5;1",
            "38;2;1;2;3;48;2;4;5;6",
            "4;58:5:3",
            "58:2::9:8:7",
            "1;58:5:3",
        ];
        for from in some {
            for to in some {
                let (from, to) = (pen(from), pen(to));
                let mut brush = Brush::default();
                let mut out = Vec::new();
                brush.dip(&from, &mut out);
                out.clear();
                brush.dip(&to, &mut out);
                assert_eq!(out.is_empty(), alike(&from, &to));
                let mut result = from.clone();
                if !out.is_empty() {
                    apply(&mut result, &Csi::read(&out));
                }
                let shown = String::from_utf8_lossy(&out).into_owned();
                assert_eq!(describe(&result), describe(&to), "by {shown:?}");
                // Never more than starting over.
                assert!(shown.len() <= "\x1b[m".len() + describe(&to).len());
            }
        }
    }

    #[test]
    fn a_link_is_opened_and_closed() {
        let mut brush = Brush::default();
        let mut out = Vec::new();
        let mut linked = pen("1");
        linked.set_hyperlink(Some(Hyperlink::new(
            Some("a"),
            "http://tower.example/".to_string(),
        )));
        brush.dip(&linked, &mut out);
        brush.dip(&linked.clone(), &mut out);
        brush.rinse(&mut out);
        assert_eq!(
            String::from_utf8_lossy(&out),
            "\x1b]8;id=a;http://tower.example/\x1b\\\x1b[1m\x1b]8;;\x1b\\\x1b[m"
        );
    }
}
