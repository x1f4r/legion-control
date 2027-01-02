//! Random output against the screen: a snapshot has to bring an empty one to the same state, and a
//! terminal built on `alacritty_terminal` has to show the same cells.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Cursor, Dimensions, Grid};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{CharsetIndex, Processor};

use super::canvas::{Canvas, Page, SETS};
use super::pen::{describe, pen_of};
use super::resize::Replay;
use super::*;

/// A small source of chance. The same seed gives the same numbers on every machine.
pub(crate) struct Chance(u64);

impl Chance {
    pub(crate) fn new(seed: u64) -> Chance {
        Chance(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub(crate) fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % end
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

const PARTS: Flags = Flags::WIDE_CHAR
    .union(Flags::WIDE_CHAR_SPACER)
    .union(Flags::WRAPLINE);

/// How a cell looks, and what it is a part of.
fn cell(cell: &Cell, next_row: Option<&Cell>) -> String {
    let mut flags = cell.flags & PARTS;
    if next_row.is_some_and(|next| paint::makes_way(cell, next)) {
        flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
    }
    // One of the terminals compared remembers where a tab was.
    let c = if cell.c == '\t' { ' ' } else { cell.c };
    let mut text = format!("{c}");
    text.extend(cell.zerowidth().unwrap_or_default());
    let looks = describe(&pen_of(cell));
    if looks != "0" {
        text += &format!("[{looks}]");
    }
    if let Some(link) = cell.hyperlink() {
        // And it makes up a name for links that have none.
        let name = Some(link.id()).filter(|name| !name.ends_with("_alacritty"));
        text += &format!("<{} {}>", name.unwrap_or_default(), link.uri());
    }
    if !flags.is_empty() {
        text += &format!("{flags:?}");
    }
    text
}

fn cells(grid: &Grid<Cell>) -> Vec<String> {
    let rows = grid.screen_lines() as i32;
    (0..rows)
        .map(|row| {
            let next = (row + 1 < rows).then(|| &grid[Line(row + 1)][Column(0)]);
            let last = grid.columns() - 1;
            let cells: Vec<String> = (0..=last)
                .map(|column| {
                    let next = next.filter(|_| column == last);
                    cell(&grid[Line(row)][Column(column)], next)
                })
                .collect();
            format!("row {row}: {}", cells.join("|"))
        })
        .collect()
}

fn cursor(cursor: &Cursor<Cell>, origin: bool, shift: CharsetIndex) -> String {
    format!(
        "{:?} waits {} pen {} sets {:?} {shift:?} origin {origin}",
        cursor.point,
        cursor.input_needs_wrap,
        cell(&cursor.template, None),
        SETS.map(|set| cursor.charsets[set]),
    )
}

fn page(page: &Page) -> Vec<String> {
    let mut all = cells(&page.grid);
    all.push(format!(
        "saved {}",
        cursor(&page.grid.saved_cursor, page.saved_origin, page.saved_shift)
    ));
    all.push(format!("keyboards {:?}", page.keyboards));
    all
}

/// Everything that is known of a terminal, in lines that can be compared.
fn state(screen: &Screen, history: bool) -> Vec<String> {
    let canvas = &screen.canvas;
    let mut all = page(&canvas.page);
    if let Some(main) = &canvas.main {
        all.extend(page(main).into_iter().map(|line| format!("main {line}")));
    }
    all.push(cursor(
        &canvas.page.grid.cursor,
        canvas.origin,
        canvas.shift,
    ));
    all.push(format!(
        "margins {} {} insert {} newline {} wraps {} shown {} keypad {}",
        canvas.top,
        canvas.bottom,
        canvas.insert,
        canvas.newline,
        canvas.wraps,
        canvas.cursor_shown,
        canvas.keypad
    ));
    let modes: Vec<String> = canvas
        .modes
        .iter()
        .filter(|(mode, on)| **on || **mode > 2004)
        .map(|(mode, on)| format!("{mode} {on}"))
        .collect();
    all.push(format!("modes {}", modes.join(", ")));
    all.push(format!(
        "style {:?} kitty {} other keys {:?} colours {:?} changed {}",
        canvas.cursor_style, canvas.kitty, canvas.other_keys, canvas.colors, canvas.recolored
    ));
    all.push(format!("title {:?} {:?}", canvas.title, canvas.titles));
    all.push(format!("tabs {:?} {}", canvas.tabs, canvas.tabs_cleared));
    all.push(format!("last {:?}", canvas.last));
    all.push(format!("rest {:?}", screen.scan.rest()));
    if history {
        let main = canvas.main.as_ref().unwrap_or(&canvas.page);
        let missing = canvas.history.missing(Some(&main.grid[Line(0)][Column(0)]));
        for line in canvas.history.last(usize::MAX, usize::MAX).ending(missing) {
            for row in Replay::new(line.width).rows(&line) {
                let cells: Vec<String> = row[..].iter().map(|one| cell(one, None)).collect();
                all.push(format!("history {} {}", line.runs_on, cells.join("|")));
            }
        }
    }
    all
}

/// What has to be true of the cells whatever a program prints.
fn check(screen: &Screen) {
    let canvas: &Canvas = &screen.canvas;
    for page in std::iter::once(&canvas.page).chain(&canvas.main) {
        let grid = &page.grid;
        let (rows, last) = (grid.screen_lines(), grid.columns() - 1);
        assert_eq!(grid.total_lines(), rows);
        assert_eq!((rows, last), (canvas.rows(), canvas.columns() - 1));
        for row in 0..rows {
            let cells = &grid[canvas::line(row)];
            for column in 0..=last {
                let flags = cells[Column(column)].flags;
                let before =
                    column > 0 && cells[Column(column - 1)].flags.contains(Flags::WIDE_CHAR);
                assert_eq!(flags.contains(Flags::WIDE_CHAR_SPACER), before);
                let ends = flags.intersects(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER);
                assert!(
                    !ends || (column == last && row + 1 < rows),
                    "{row} {column}"
                );
                assert!(column < last || !flags.contains(Flags::WIDE_CHAR));
            }
            if cells[Column(last)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                let below = &grid[canvas::line(row + 1)][Column(0)];
                assert!(below.flags.contains(Flags::WIDE_CHAR), "{row}");
            }
        }
        for cursor in [&grid.cursor, &grid.saved_cursor] {
            let (row, column) = (cursor.point.line.0 as usize, cursor.point.column.0);
            assert!(row < rows && column <= last);
            assert!(!cursor.input_needs_wrap || column == last);
        }
    }
    let (row, column) = canvas.place();
    let cursor = &canvas.page.grid.cursor;
    let flags = canvas.page.grid[canvas::line(row)][Column(column)].flags;
    assert!(!cursor.input_needs_wrap || !flags.contains(Flags::WRAPLINE));
    assert!(canvas.top < canvas.bottom && canvas.bottom <= canvas.rows());
    assert!(!canvas.origin || (canvas.top..canvas.bottom).contains(&row));
    assert_eq!(canvas.tabs.len(), canvas.columns());
}

fn same(one: &Screen, other: &Screen, history: bool, what: &str) {
    let (one, other) = (state(one, history), state(other, history));
    for (one, other) in one.iter().zip(&other) {
        assert_eq!(one, other, "{what}");
    }
    assert_eq!(one.len(), other.len(), "{what}");
}

/// Text that every terminal paints alike.
pub(super) const PLAIN: [&str; 12] = [
    "a", "bc", "def ", "0123456", "  ", "é", "│", "\r\n", "\r\n", "\n", "\r", "\x08",
];
/// Characters that take two cells or none.
pub(super) const WIDE: [&str; 7] = [
    "世",
    "世界",
    "😀",
    "e\u{301}",
    "👩\u{200d}💻",
    "x世",
    "\u{308}",
];
pub(super) const LOOKS: [&str; 18] = [
    "\x1b[m",
    "\x1b[1m",
    "\x1b[22m",
    "\x1b[2;3m",
    "\x1b[4m",
    "\x1b[4:3m",
    "\x1b[24m",
    "\x1b[7m",
    "\x1b[8;9m",
    "\x1b[28m",
    "\x1b[31m",
    "\x1b[44m",
    "\x1b[49m",
    "\x1b[97;100m",
    "\x1b[38;5;99m",
    "\x1b[48;2;1;2;3m",
    "\x1b[58:5:7m",
    "\x1b]8;id=n;http://tower.example/a\x1b\\",
];
pub(super) const LINKS: [&str; 3] = [
    "\x1b]8;;http://nas.example/b\x07",
    "\x1b]8;;\x1b\\",
    "\x1b]8;;\x1b\\",
];
/// What moves, clears and scrolls.
pub(super) const EDITS: [&str; 34] = [
    "\x1b[H",
    "\x1b[3;5H",
    "\x1b[2;99H",
    "\x1b[99;1H",
    "\x1b[C",
    "\x1b[3D",
    "\x1b[7G",
    "\x1b[2d",
    "\x1b[K",
    "\x1b[2K",
    "\x1b[1K",
    "\x1b[J",
    "\x1b[2J",
    "\x1b[X",
    "\x1b[4X",
    "\x1b[@",
    "\x1b[3@",
    "\x1b[P",
    "\x1b[L\r",
    "\x1b[2L\r",
    "\x1b[M\r",
    "\x1b[2M\r",
    "\x1b[S",
    "\x1b[2S",
    "\x1b[T",
    "\x1bM",
    "\x1bD",
    "\x1bE",
    "\x1b7",
    "\x1b8",
    "\x1b(0",
    "\x1b(B",
    "\x1b[4h",
    "\x1b[4l",
];
/// What terminals do not agree on, or what has no effect on cells.
const OTHERS_TOO: [&str; 84] = [
    "\x1b[A",
    "\x1b[2A",
    "\x1b[B",
    "\x1b[3E",
    "\x1b[F",
    "\t",
    "\t",
    "\x1b[2I",
    "\x1b[Z",
    "\x1bH",
    "\x1b[g",
    "\x1b[3g",
    "\x1b[?5W",
    "\x1b[1J",
    "\x1b[3J",
    "\x1b[2;4r",
    "\x1b[3r",
    "\x1b[r",
    "\x1b[1;3r",
    "\x1b[?6h",
    "\x1b[?6h",
    "\x1b[?6l",
    "\x1b[?7l",
    "\x1b[?7h",
    "\x1b[?25l",
    "\x1b[?25h",
    "\x1b[20h",
    "\x1b[20l",
    "\x1b=",
    "\x1b>",
    "\x1b)0",
    "\x0e",
    "\x0f",
    "\x1bn",
    "\x1b*0",
    "\x1b[?1049h",
    "\x1b[?1049h",
    "\x1b[?1049l",
    "\x1b[?47h",
    "\x1b[?47l",
    "\x1b[?1048h",
    "\x1b[?1048l",
    "a\x1b[3b",
    "世\x1b[2b",
    "b\x1b[2b\x1b[b",
    "q\x1b[40b",
    "\x1b[?1h",
    "\x1b[?1l",
    "\x1b[?1000h",
    "\x1b[?1002;1006h",
    "\x1b[?1000l",
    "\x1b[?1004h",
    "\x1b[?2004h",
    "\x1b[?2004l",
    "\x1b[?1007l",
    "\x1b[?2027h",
    "\x1b[3 q",
    "\x1b[0 q",
    "\x1b[>1u",
    "\x1b[>5u",
    "\x1b[<u",
    "\x1b[=3;2u",
    "\x1b[>4;2m",
    "\x1b]4;1;#102030\x1b\\",
    "\x1b]104;1\x07",
    "\x1b]10;rgb:1/2/3\x07",
    "\x1b]110\x07",
    "\x1b]2;me@tower: ~\x07",
    "\x1b]0;\x07",
    "\x1b[22;0t",
    "\x1b[23;0t",
    "\x1b#8",
    "\x1b[!p",
    "\x1bc",
    "\x1b[3\x1b[1m",
    "\x1b[2\rC",
    "\x18",
    "\x1bPq#0~\x1b\\",
    "\x1b_Ga=t;x\x1b\\",
    "\u{85}",
    "\u{9b}31m",
    "\x07",
    "\x1b[",
    "\x1b]2;",
];

/// Random output. Most of it is text, as in real output.
pub(super) fn output(chance: &mut Chance, length: usize, kinds: &[&[&str]]) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..length {
        let kind = kinds[chance.below(kinds.len())];
        out.extend_from_slice(chance.one(kind).as_bytes());
    }
    out
}

const EVERYTHING: [&[&str]; 9] = [
    &PLAIN,
    &PLAIN,
    &PLAIN,
    &WIDE,
    &LOOKS,
    &LINKS,
    &EDITS,
    &EDITS,
    &OTHERS_TOO,
];

#[test]
fn a_snapshot_brings_an_empty_terminal_to_the_same_state() {
    for seed in 0..4000 {
        let mut chance = Chance::new(seed);
        let size = [(2, 1), (3, 2), (5, 4), (8, 3), (12, 6), (20, 5)][chance.below(6)];
        let length = 5 + chance.below(120);
        let bytes = output(&mut chance, length, &EVERYTHING);
        let cut = chance.below(bytes.len() + 1);
        let mut first = Screen::new(size.0, size.1, 1 << 20);
        first.feed(&bytes[..cut]);
        check(&first);
        let snapshot = first.snapshot(u32::MAX);
        let mut second = Screen::new(size.0, size.1, 1 << 20);
        second.feed(&snapshot);
        let what = format!(
            "seed {seed}, {size:?}\n{}\n{}",
            bytes[..cut].escape_ascii(),
            snapshot.escape_ascii()
        );
        same(&first, &second, true, &what);
        // And what comes next has the same effect on both.
        for byte in &bytes[cut..] {
            first.feed(&[*byte]);
        }
        second.feed(&bytes[cut..]);
        check(&first);
        let what = format!("{what}\nthen {}", bytes[cut..].escape_ascii());
        same(&first, &second, true, &what);
    }
}

#[test]
fn a_snapshot_works_at_every_byte() {
    for seed in 0..40 {
        let mut chance = Chance::new(seed + 1_000_000);
        let bytes = output(&mut chance, 60, &EVERYTHING);
        let mut first = Screen::new(9, 4, 1 << 20);
        for (at, byte) in bytes.iter().enumerate() {
            first.feed(&[*byte]);
            let mut second = Screen::new(9, 4, 1 << 20);
            second.feed(&first.snapshot(u32::MAX));
            let what = format!("seed {seed}, byte {at}, {}", bytes[..=at].escape_ascii());
            same(&first, &second, true, &what);
        }
    }
}

/// A cell that a wide character left empty, because it did not fit, belongs to that character
/// alone and not to the next one that is put there.
#[test]
fn a_skipped_cell_is_forgotten_with_the_wide_character_below_it() {
    let over = [
        "xy",
        "x",
        "é",
        "\x1b[2Gx",
        "\x1b[4hx\x1b[4l",
        "\x1b[K",
        "\x1b[X",
        "\x1b[2X",
        "\x1b[P",
        "\x1b[@",
        "\x1b[L",
        "\x1b[M",
        "\x1b[J",
        "\x1b[2J",
        "\x1b#8",
        "\x1b[1L",
        "\x1b[2;3r\x1b[2H\x1b[M\x1b[r",
        "\x1b[2;3r\x1b[2H\x1bM\x1b[r",
    ];
    // The line that was too long stands on the screen, or only its second row does.
    for (start, row) in [("abcd世", 2), ("abcd世\r\n\n", 1)] {
        for over in over {
            let mut first = Screen::new(5, 3, 1 << 20);
            first.feed(format!("{start}\x1b[{row}H{over}").as_bytes());
            check(&first);
            let mut second = Screen::new(5, 3, 1 << 20);
            second.feed(&first.snapshot(u32::MAX));
            let what = format!("{start:?}, {over:?}");
            same(&first, &second, true, &what);
            for screen in [&mut first, &mut second] {
                screen.feed(format!("\x1b[{row}H界").as_bytes());
                check(screen);
            }
            same(&first, &second, true, &what);
        }
    }
}

/// A viewer that has shown something else gets there as well.
#[test]
fn a_snapshot_forgets_what_a_terminal_showed_before() {
    for seed in 0..1500 {
        let mut chance = Chance::new(seed + 2_000_000);
        let bytes = output(&mut chance, 80, &EVERYTHING);
        let cut = chance.below(bytes.len() + 1);
        let mut first = Screen::new(10, 4, 1 << 20);
        first.feed(&bytes);
        // It has missed what came after the cut.
        let mut second = Screen::new(10, 4, 1 << 20);
        second.feed(&bytes[..cut]);
        second.feed(&first.snapshot(0));
        let what = format!("seed {seed}, cut {cut}, {}", bytes.escape_ascii());
        let parts = |screen: &Screen| -> Vec<String> {
            let mut all = state(screen, false);
            // The titles that it put aside are still there, and nobody counts on them.
            all.retain(|line| !line.starts_with("title"));
            all
        };
        for (one, other) in parts(&first).iter().zip(&parts(&second)) {
            assert_eq!(one, other, "{what}");
        }
        assert_eq!(first.title(), second.title());
    }
}

#[test]
fn any_change_of_the_size_leaves_a_screen_that_a_snapshot_can_paint() {
    for seed in 0..3000 {
        let mut chance = Chance::new(seed + 3_000_000);
        let mut size = (1 + chance.below(14) as u16, 1 + chance.below(7) as u16);
        let mut first = Screen::new(size.0, size.1, 1 << 16);
        let mut story = format!("{size:?}");
        for _ in 0..1 + chance.below(8) {
            let length = chance.below(40);
            let bytes = output(&mut chance, length, &EVERYTHING);
            story += &format!(" {} ", bytes.escape_ascii());
            first.feed(&bytes);
            check(&first);
            size = (1 + chance.below(14) as u16, 1 + chance.below(7) as u16);
            story += &format!("{size:?}");
            first.resize(size.0, size.1);
            check(&first);
            let mut second = Screen::new(size.0, size.1, 1 << 16);
            second.feed(&first.snapshot(u32::MAX));
            same(&first, &second, false, &format!("seed {seed}: {story}"));
            // Nothing is left behind that would show later.
            let bytes = output(&mut chance, 20, &EVERYTHING);
            story += &format!(" {} ", bytes.escape_ascii());
            for screen in [&mut first, &mut second] {
                screen.feed(&bytes);
                check(screen);
            }
            same(&first, &second, false, &format!("seed {seed}: {story}"));
        }
    }
}

/// Where these characters stand on a screen of this width, and where the cursor is behind the last
/// one: its row and column, and whether it waits behind the last column.
fn places(text: &str, columns: usize) -> Vec<(usize, usize, bool)> {
    let (mut row, mut column) = (0, 0);
    let mut all = Vec::new();
    for c in text.chars() {
        let width = if c.is_ascii() { 1 } else { 2 };
        if column + width > columns {
            (row, column) = (row + 1, 0);
        }
        all.push((row, column, false));
        column += width;
    }
    all.push((row, column.min(columns - 1), column == columns));
    all
}

/// Every text of so many characters that take one cell or two. No two of them are the same.
fn texts(length: usize) -> impl Iterator<Item = String> {
    (0..1u32 << length).map(move |which| {
        let one = |at: usize| match which >> at & 1 {
            0 => char::from(b'a' + at as u8),
            _ => "世界漢字仮名交文".chars().nth(at).unwrap(),
        };
        (0..length).map(one).collect()
    })
}

fn stands(screen: &Screen) -> (usize, usize, bool) {
    let (row, column) = screen.canvas.place();
    (row, column, screen.canvas.pending())
}

/// All that can be read, in one line and without the blanks.
fn letters(screen: &Screen) -> String {
    let all = screen.text(u32::MAX);
    all.chars().filter(|c| !c.is_whitespace()).collect()
}

/// A program that goes on printing after a change of the size prints behind its text, whatever does
/// not fit into the last column.
#[test]
fn text_goes_on_behind_the_last_character_after_any_change_of_the_size() {
    for text in (1..=6).flat_map(texts) {
        for (from, to) in (2..=8).flat_map(|from| (2..=8).map(move |to| (from, to))) {
            for rows in 1..=3 {
                let mut screen = Screen::new(from, rows, 1 << 16);
                screen.feed(text.as_bytes());
                let (mut all, mut whole) = (text.clone(), true);
                // And once more, with what the first change has made of it.
                let changes = [
                    (to, 4 - rows, "Y"),
                    (9 - to.min(7), 4 - rows, "Z"),
                    (from, rows, "末"),
                ];
                for (cols, rows, more) in changes {
                    // What was above the screen once does not break with the rest.
                    whole &= screen.canvas.history.len() == 0;
                    screen.resize(cols, rows);
                    check(&screen);
                    let (_, column, waits) = stands(&screen);
                    let wanted = *places(&all, usize::from(cols)).last().unwrap();
                    let what = format!("{text} from {from} to {to}: {all} at {cols}x{rows}");
                    if whole {
                        assert_eq!((column, waits), (wanted.1, wanted.2), "{what}");
                    }
                    screen.feed(more.as_bytes());
                    all += more;
                    assert_eq!(letters(&screen), all, "{what}");
                }
            }
        }
    }
}

/// So does one that had moved the cursor, or saved it, and nothing leaves the screen as long as
/// there is room below.
#[test]
fn cursors_stay_at_their_character_after_any_change_of_the_size() {
    for text in (1..=5).flat_map(texts) {
        let count = text.chars().count();
        let sizes = (2..=7).flat_map(|from| (2..=7).map(move |to| (from, to)));
        for (from, to) in sizes.filter(|(from, to)| from != to) {
            let before = places(&text, from);
            let after = places(&text, to);
            for at in 0..=count {
                // What is printed there takes the place of one character.
                let over = |text: &str| -> String {
                    let all = text.chars().enumerate();
                    all.map(|(one, c)| if one == at { 'X' } else { c })
                        .collect()
                };
                let what = format!("{text}, {from} to {to}, at {at}");
                let (row, column, _) = before[at];

                let mut moved = Screen::new(from as u16, 12, 1 << 16);
                moved.feed(format!("{text}\x1b[{};{}H", row + 1, column + 1).as_bytes());
                if at < count {
                    moved.resize(to as u16, 12);
                    check(&moved);
                    assert_eq!(stands(&moved), after[at], "{what}");
                    moved.feed(b"X");
                    assert_eq!(letters(&moved), over(&text), "{what}");
                }

                let (front, rest): (String, String) = (
                    text.chars().take(at).collect(),
                    text.chars().skip(at).collect(),
                );
                // Once while the program that saved it is shown, and once while an editor is.
                let waits = places(&front, from).last().unwrap().2;
                for editor in [false, true] {
                    if editor && waits && at < count {
                        // What it waits behind ends its line then, so the rest is another one.
                        continue;
                    }
                    let mut saved = Screen::new(from as u16, 12, 1 << 16);
                    saved.feed(format!("{front}\x1b7{rest}").as_bytes());
                    if editor {
                        saved.feed(b"\x1b[?47hvim");
                    }
                    saved.resize(to as u16, 12);
                    check(&saved);
                    if editor {
                        saved.feed(b"\x1b[?47l");
                    } else {
                        assert_eq!(stands(&saved), after[count], "{what}");
                        saved.feed(b"Z");
                        assert_eq!(letters(&saved), format!("{text}Z"), "{what}");
                    }
                    saved.feed(b"\x1b8");
                    // It may wait in front of what was printed since, which is the same place.
                    if editor || at < count {
                        assert_eq!(stands(&saved), after[at], "{what}, {editor}");
                    }
                    saved.feed(b"X");
                    let all = if editor || at == count {
                        over(&format!("{text} "))
                    } else {
                        over(&format!("{text}Z"))
                    };
                    assert_eq!(letters(&saved), all.trim_end(), "{what}, {editor}");
                    assert_eq!(saved.canvas.history.len(), 0, "{what}");
                }
            }
        }
    }
}

/// As long as all of it has room, a change of the size can be taken back. Only blanks at the end of
/// a line may not come back, if there were so many that they had a row of their own.
#[test]
fn a_change_of_the_size_and_back_leaves_everything_in_its_place() {
    const TEXT: [&str; 7] = ["a", "bc", "0123456", "é", "\r\n", "\r\n", "\n"];
    // A skipped cell keeps its looks when the character below it gets others, and here both get the
    // same. So it is either new looks or going back.
    const KINDS: [&[&str]; 2] = [
        &["\x1b[m", "\x1b[31m", "\x1b[44m", "\x1b[7C"],
        &["\r", "\x08", "\x1b[2D", "\x1b[7C"],
    ];
    for seed in 0..1500 {
        let mut chance = Chance::new(seed + 6_000_000);
        let (cols, other) = (2 + chance.below(12) as u16, 2 + chance.below(12) as u16);
        let bytes = output(
            &mut chance,
            25,
            &[&TEXT, &TEXT, &WIDE, KINDS[seed as usize % 2]],
        );
        let mut screen = Screen::new(cols, 120, 1 << 16);
        screen.feed(&bytes);
        let all = state(&screen, true);
        screen.resize(other, 120);
        check(&screen);
        assert_eq!(screen.canvas.history.len(), 0);
        screen.resize(cols, 120);
        check(&screen);
        let back = state(&screen, true);
        let what = format!("seed {seed}, {cols} and {other}: {}", bytes.escape_ascii());
        for (one, other) in all.iter().zip(&back) {
            // The last character can no longer be repeated, nor do the tab stops matter here.
            if !one.starts_with("last") {
                assert_eq!(one, other, "{what}");
            }
        }
    }
}

/// A cell that was left empty for a wide character is a place like any other for the cursor.
#[test]
fn text_in_a_skipped_cell_leaves_the_wide_character_alone() {
    for to in 2..=9 {
        let mut screen = Screen::new(5, 4, 1 << 16);
        screen.feed("abcd世e\x1b[1;5H".as_bytes());
        screen.resize(to, 4);
        check(&screen);
        screen.feed(b"X");
        assert_eq!(letters(&screen), "abcdX世e", "{to}");
    }
}

struct Size(usize, usize);

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1
    }

    fn screen_lines(&self) -> usize {
        self.1
    }

    fn columns(&self) -> usize {
        self.0
    }
}

/// What a whole other terminal shows after this output.
fn other_terminal(columns: u16, rows: u16, bytes: &[u8]) -> Term<VoidListener> {
    let config = Config {
        kitty_keyboard: true,
        ..Config::default()
    };
    let size = Size(usize::from(columns), usize::from(rows));
    let mut term = Term::new(config, &size, VoidListener);
    Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut term, bytes);
    term
}

/// `runs_on` says whether both have to agree on which rows are parts of one line.
fn shows_the_same(screen: &Screen, term: &Term<VoidListener>, runs_on: bool, what: &str) {
    let canvas = &screen.canvas;
    let shown = |grid: &Grid<Cell>| {
        let mut all = cells(grid);
        for row in &mut all {
            // That terminal forgets the second when something else is written below.
            for flag in [
                "LEADING_WIDE_CHAR_SPACER",
                "WRAPLINE | LEADING_WIDE_CHAR_SPACER",
            ] {
                let less = if flag.starts_with('W') {
                    "WRAPLINE"
                } else {
                    ""
                };
                *row = row.replace(&format!("Flags({flag})"), &format!("Flags({less})"));
            }
            if !runs_on {
                *row = row
                    .replace("Flags(WRAPLINE)", "")
                    .replace("WRAPLINE | ", "");
            }
        }
        all
    };
    for (one, other) in shown(&canvas.page.grid).iter().zip(&shown(term.grid())) {
        assert_eq!(one, other, "{what}");
    }
    let (one, other) = (&canvas.page.grid.cursor, &term.grid().cursor);
    assert_eq!(one.point, other.point, "{what}");
    assert_eq!(one.input_needs_wrap, other.input_needs_wrap, "{what}");
    assert_eq!(
        cell(&one.template, None),
        cell(&other.template, None),
        "{what}"
    );
}

#[test]
fn cells_change_as_in_a_terminal_of_the_same_library() {
    // That terminal leaves halves of wide characters behind when cells move, so either the one or
    // the other.
    let kinds: [&[&[&str]]; 2] = [
        &[&PLAIN, &PLAIN, &LOOKS, &LINKS, &EDITS, &EDITS],
        &[
            &PLAIN,
            &PLAIN,
            &WIDE,
            &LOOKS,
            &[
                "\x1b[H",
                "\x1b[2;3H",
                "\x1b[S",
                "\x1bM",
                "\x1b[2K",
                "\x1b[L\r",
            ],
        ],
    ];
    for seed in 0..4000 {
        let mut chance = Chance::new(seed + 4_000_000);
        let size = [(9, 3), (12, 5), (20, 4)][chance.below(3)];
        let length = 5 + chance.below(100);
        let bytes = output(&mut chance, length, kinds[seed as usize % 2]);
        let mut screen = Screen::new(size.0, size.1, 1 << 20);
        screen.feed(&bytes);
        let term = other_terminal(size.0, size.1, &bytes);
        let what = format!("seed {seed}, {size:?}, {}", bytes.escape_ascii());
        shows_the_same(&screen, &term, false, &what);
    }
}

#[test]
fn a_snapshot_looks_the_same_in_another_terminal() {
    for seed in 0..4000 {
        let mut chance = Chance::new(seed + 5_000_000);
        let size = [(9, 3), (12, 5), (20, 4)][chance.below(3)];
        let length = 5 + chance.below(100);
        let bytes = output(&mut chance, length, &EVERYTHING);
        let mut screen = Screen::new(size.0, size.1, 1 << 20);
        screen.feed(&bytes);
        if matches!(screen.canvas.shift, CharsetIndex::G2 | CharsetIndex::G3) {
            // That terminal knows only two sets of characters.
            screen.feed(b"\x0f");
        }
        if !screen.scan.is_idle() {
            // That terminal obeys a control character inside a sequence before the sequence ends.
            screen.feed(b"\x18");
        }
        let snapshot = screen.snapshot(100);
        let term = other_terminal(size.0, size.1, &snapshot);
        let what = format!(
            "seed {seed}, {size:?}\n{}\n{}",
            bytes.escape_ascii(),
            snapshot.escape_ascii()
        );
        shows_the_same(&screen, &term, true, &what);
        for (flag, number) in [
            (TermMode::APP_CURSOR, 1),
            (TermMode::APP_KEYPAD, 66),
            (TermMode::ORIGIN, 6),
            (TermMode::LINE_WRAP, 7),
            (TermMode::SHOW_CURSOR, 25),
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::SGR_MOUSE, 1006),
            (TermMode::ALTERNATE_SCROLL, 1007),
            (TermMode::BRACKETED_PASTE, 2004),
            (TermMode::ALT_SCREEN, 1049),
        ] {
            assert_eq!(term.mode().contains(flag), screen.mode(number), "{what}");
        }
        for (flag, bit) in [
            (TermMode::DISAMBIGUATE_ESC_CODES, 1),
            (TermMode::REPORT_EVENT_TYPES, 2),
            (TermMode::REPORT_ALTERNATE_KEYS, 4),
        ] {
            let on = screen.keyboard() & bit != 0;
            assert_eq!(term.mode().contains(flag), on, "{what}");
        }
    }
}

/// A program can name any number of modes that mean nothing. Those that a viewer acts on are kept
/// all the same, or its terminal would paste without marks.
#[test]
fn modes_that_mean_nothing_push_out_none_that_do() {
    let junk = |from: u16| -> String {
        (from..from + 100)
            .map(|mode| format!("\x1b[?{mode}h"))
            .collect()
    };
    for reset in ["", "\x1bc", "\x1b[!p"] {
        let mut screen = Screen::new(20, 3, 0);
        screen.feed(junk(3000).as_bytes());
        screen.feed(reset.as_bytes());
        for mode in [1, 9, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016, 2004] {
            screen.feed(format!("\x1b[?{mode}h").as_bytes());
            assert!(screen.mode(mode), "{mode}");
            let mut again = Screen::new(20, 3, 0);
            again.feed(&screen.snapshot(0));
            assert!(again.mode(mode), "{mode}");
            screen.feed(format!("\x1b[?{mode}l").as_bytes());
            assert!(!screen.mode(mode), "{mode}");
        }
        screen.feed(b"\x1b[?1007l");
        assert!(!screen.mode(1007));
        // Of the others there are never more than a few, and one that is off makes room.
        screen.feed(junk(4000).replace('h', "l").as_bytes());
        screen.feed(b"\x1b[?2027h");
        let snapshot = screen.snapshot(0).escape_ascii().to_string();
        assert_eq!(snapshot.contains("2027"), reset == "\x1bc");
        assert!(snapshot.len() < 1000, "{snapshot}");
    }
}

/// What a cleared row had behind it goes with the next clearing, whatever the size was before.
#[test]
fn no_colour_stays_behind_after_a_change_of_the_size() {
    for (before, after) in [
        ("\x1b[44m\x1b[2J", "\x1b[m\x1b[2J\x1b[Hhello"),
        ("\x1b[44m\x1b[2J", "\x1bchello"),
        ("\x1b[44m\x1b[S", "\x1b[m\x1b[2J\x1b[Hhello"),
        (
            "\x1b[?1049h\x1b[44m\x1b[H\x1b[J",
            "\x1b[m\x1b[?1049l\x1b[?1049h\x1b[Hhello",
        ),
    ] {
        for (cols, rows) in [(20, 3), (11, 5), (20, 2), (7, 3)] {
            let mut screen = Screen::new(10, 3, 1 << 16);
            screen.feed(before.as_bytes());
            screen.resize(cols, rows);
            screen.feed(after.as_bytes());
            let snapshot = screen.snapshot(0).escape_ascii().to_string();
            let what = format!("{before:?} {cols}x{rows} {after:?}: {snapshot}");
            assert!(!snapshot.contains("44m"), "{what}");
            let canvas = &screen.canvas;
            for page in [Some(&canvas.page), canvas.spare.as_ref()]
                .into_iter()
                .flatten()
            {
                for row in 0..canvas.rows() {
                    for cell in &page.grid[canvas::line(row)] {
                        assert_eq!(cell.bg, Cell::default().bg, "{what}");
                    }
                }
            }
        }
    }
}

/// Repeated more often than there are cells, a character fills the screen, and the cursor still
/// ends where it does in another terminal.
#[test]
fn a_character_is_repeated_as_in_another_terminal() {
    for (cols, rows) in [(2, 1), (9, 1), (9, 4), (7, 3), (12, 5)] {
        for c in ["q", "é", "世"] {
            let cells = usize::from(cols) * usize::from(rows);
            for count in (1..=3 * cells).step_by(1 + cells / 9).chain([999, 65_535]) {
                for start in ["", "ab", "\x1b[99;99H", "\x1b[2;3r\x1b[9H", "\x1b[?7l"] {
                    // What margins beyond the last row mean is not the same everywhere, nor where
                    // the cursor waits if a wide character has no room and must not wrap.
                    if (rows < 3 && start.contains('r')) || (c == "世" && start.ends_with("7l")) {
                        continue;
                    }
                    let bytes = format!("{start}{c}\x1b[{count}b");
                    let mut screen = Screen::new(cols, rows, 1 << 16);
                    screen.feed(bytes.as_bytes());
                    check(&screen);
                    let term = other_terminal(cols, rows, bytes.as_bytes());
                    shows_the_same(&screen, &term, false, &format!("{cols}x{rows} {bytes:?}"));
                }
            }
        }
    }
}

/// A terminal with one row has nothing below the cell that a wide character skips.
#[test]
fn a_skipped_cell_is_no_blank_in_the_lines_above_a_single_row() {
    for (cols, text, wanted) in [
        (2, "x世", "x世"),
        (5, "abcd世ef", "abcd世ef"),
        (5, "abcd世世世x", "abcd世世世x"),
        (5, "\x1b[41mabcd世", "abcd世"),
        // Something else came there in the end, so it is one.
        (5, "abcd世\x1b[2Ky", "abcd   y"),
        (5, "abcd世\rzz", "abcd zz"),
        (5, "abcd世\r\n", "abcd世"),
    ] {
        for rows in [1, 2] {
            let mut screen = Screen::new(cols, rows, 1 << 16);
            screen.feed(text.as_bytes());
            check(&screen);
            assert_eq!(screen.text(u32::MAX), wanted, "{rows} rows, {text:?}");
            let mut again = Screen::new(cols, rows, 1 << 16);
            again.feed(&screen.snapshot(u32::MAX));
            same(&screen, &again, true, text);
        }
    }
}
