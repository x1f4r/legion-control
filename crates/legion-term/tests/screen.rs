//! The screen of a terminal, its snapshots and the questions of its program, with what real
//! programs have printed, against another terminal, and with output that means harm.
//!
//! The recordings in `tests/screen/` were made at 100 columns and 30 rows, with names that belong to
//! nobody. They are kept as text: `\xNN`, `\r`, `\n` and `\\` stand for bytes, and line ends of the
//! file for nothing.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, Osc52};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use legion_os::capped_alloc::{CappedAlloc, live_bytes, peak_bytes, set_memory_cap};
use legion_term::query::Filter;
use legion_term::screen::Screen;
use legion_wire::{Frame, FrameWriter, MAX_DATA, Zip, tag};

#[path = "screen/makes.rs"]
mod makes;

#[global_allocator]
static COUNTING: CappedAlloc = CappedAlloc::new();

/// The memory is counted for the whole process, so the tests here take turns.
fn alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

const SCROLLBACK: usize = 4 * 1024 * 1024;
const ALL: u32 = u32::MAX;

const RECORDINGS: [(&str, &str); 4] = [
    ("vim", include_str!("screen/vim.txt")),
    ("htop", include_str!("screen/htop.txt")),
    ("less", include_str!("screen/less.txt")),
    ("wide", include_str!("screen/wide.txt")),
];
const SIZE: (u16, u16) = (100, 30);

fn recording(name: &str) -> Vec<u8> {
    let (_, text) = RECORDINGS.iter().find(|(one, _)| *one == name).unwrap();
    let mut bytes = Vec::new();
    let mut rest = text.chars();
    while let Some(one) = rest.next() {
        match one {
            '\r' | '\n' => {}
            '\\' => match rest.next().unwrap() {
                'x' => {
                    let digits: String = rest.by_ref().take(2).collect();
                    bytes.push(u8::from_str_radix(&digits, 16).unwrap());
                }
                'r' => bytes.push(b'\r'),
                'n' => bytes.push(b'\n'),
                '\\' => bytes.push(b'\\'),
                other => panic!("\\{other}"),
            },
            one => bytes.extend_from_slice(one.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    bytes
}

/// What a terminal tells the window it is in.
#[derive(Clone, Default)]
struct Told(Arc<Mutex<Vec<Event>>>);

impl EventListener for Told {
    fn send_event(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

struct Size(u16, u16);

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        usize::from(self.1)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.1)
    }

    fn columns(&self) -> usize {
        usize::from(self.0)
    }
}

/// Another terminal, which knows nothing of the code that is tested.
struct Viewer {
    term: Term<Told>,
    reader: Processor<StdSyncHandler>,
    told: Told,
}

impl Viewer {
    fn new((cols, rows): (u16, u16)) -> Viewer {
        let told = Told::default();
        let config = Config {
            kitty_keyboard: true,
            osc52: Osc52::CopyPaste,
            ..Config::default()
        };
        Viewer {
            term: Term::new(config, &Size(cols, rows), told.clone()),
            reader: Processor::new(),
            told,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.reader.advance(&mut self.term, bytes);
    }

    /// What it wants to send to the program.
    fn answers(&self) -> Vec<String> {
        let told = self.told.0.lock().unwrap();
        told.iter()
            .filter(|event| {
                matches!(
                    event,
                    Event::PtyWrite(_)
                        | Event::ColorRequest(..)
                        | Event::ClipboardLoad(..)
                        | Event::TextAreaSizeRequest(_)
                )
            })
            .map(|event| format!("{event:?}"))
            .collect()
    }

    /// What it has put on the clipboard.
    fn copied(&self) -> Vec<String> {
        let told = self.told.0.lock().unwrap();
        told.iter()
            .filter(|event| matches!(event, Event::ClipboardStore(..)))
            .map(|event| format!("{event:?}"))
            .collect()
    }

    fn title(&self) -> String {
        let told = self.told.0.lock().unwrap();
        told.iter()
            .rev()
            .find_map(|event| match event {
                Event::Title(title) => Some(title.clone()),
                Event::ResetTitle => Some(String::new()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Everything that can be seen of it, in lines that can be compared.
    fn state(&self) -> Vec<String> {
        let grid = self.term.grid();
        let first = -(grid.history_size() as i32);
        let mut all: Vec<String> = (first..grid.screen_lines() as i32)
            .map(|line| {
                let row = &grid[Line(line)];
                let cells: Vec<String> = (0..grid.columns())
                    .map(|column| cell(&row[Column(column)]))
                    .collect();
                format!("{line}: {}", cells.join(""))
            })
            .collect();
        all.push(format!(
            "cursor {:?} {} {}",
            grid.cursor.point,
            grid.cursor.input_needs_wrap,
            cell(&grid.cursor.template)
        ));
        all.push(format!("saved {:?}", grid.saved_cursor.point));
        all.push(format!("style {:?}", self.term.cursor_style()));
        all.push(format!("modes {:?}", *self.term.mode()));
        all.push(format!("title {}", self.title()));
        all
    }
}

/// A cell with its looks, which are named only where there are any.
fn cell(cell: &Cell) -> String {
    // It keeps a tab where the cursor jumped from, and marks where a line goes on that it has long
    // cleared. The tests in the crate itself look at the latter.
    let c = if cell.c == '\t' { ' ' } else { cell.c };
    let flags = cell.flags - Flags::WRAPLINE - Flags::LEADING_WIDE_CHAR_SPACER;
    let mut text = String::from(c);
    text.extend(cell.zerowidth().unwrap_or_default());
    let plain = Cell::default();
    if (cell.fg, cell.bg, flags) != (plain.fg, plain.bg, plain.flags) {
        text += &format!("[{:?} {:?} {flags:?}]", cell.fg, cell.bg);
    }
    if let Some(color) = cell.underline_color() {
        text += &format!("[{color:?}]");
    }
    if let Some(link) = cell.hyperlink() {
        text += &format!("<{}>", link.uri());
    }
    text
}

fn same(one: &[String], other: &[String], what: &str) {
    for (one, other) in one.iter().zip(other) {
        assert_eq!(one, other, "{what}");
    }
    assert_eq!(one.len(), other.len(), "{what}");
}

#[test]
fn a_snapshot_looks_like_what_the_program_painted_in_another_terminal() {
    let _turn = alone();
    for (name, _) in RECORDINGS {
        let bytes = recording(name);
        let mut screen = Screen::new(SIZE.0, SIZE.1, SCROLLBACK);
        let mut painted = Viewer::new(SIZE);
        for (part, next) in bytes.chunks(331).enumerate() {
            screen.feed(next);
            painted.feed(next);
            let mut shown = Viewer::new(SIZE);
            shown.feed(&screen.snapshot(ALL));
            let what = format!("{name}, part {part}");
            same(&painted.state(), &shown.state(), &what);
            assert_eq!(screen.title(), painted.title(), "{what}");
            assert!(shown.answers().is_empty() && shown.copied().is_empty());
        }
    }
}

#[test]
fn a_screen_made_from_a_snapshot_goes_on_like_the_first_one() {
    let _turn = alone();
    for (name, _) in RECORDINGS {
        let bytes = recording(name);
        let mut first = Screen::new(SIZE.0, SIZE.1, SCROLLBACK);
        let mut later: Option<Screen> = None;
        for (part, next) in bytes.chunks(997).enumerate() {
            first.feed(next);
            if let Some(later) = &mut later {
                later.feed(next);
                assert_eq!(
                    later.snapshot(ALL).escape_ascii().to_string(),
                    first.snapshot(ALL).escape_ascii().to_string(),
                    "{name}, part {part}"
                );
            }
            // From the latest snapshot one time, and further on from an older one the next.
            if part % 3 == 0 {
                let mut fresh = Screen::new(SIZE.0, SIZE.1, SCROLLBACK);
                fresh.feed(&first.snapshot(ALL));
                assert_eq!(fresh.text(ALL), first.text(ALL));
                assert_eq!(fresh.cursor(), first.cursor());
                assert_eq!(fresh.alt(), first.alt());
                assert_eq!(fresh.title(), first.title());
                later = Some(fresh);
            }
        }
    }
}

/// What a filter lets through, and what it answers.
fn pass(filter: &mut Filter, screen: &mut Screen, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (mut out, mut answers) = (Vec::new(), Vec::new());
    filter.pass(bytes, screen, &mut out, &mut answers);
    (out, answers)
}

#[test]
fn a_viewer_sees_all_of_a_program_but_its_questions() {
    let _turn = alone();
    for (name, _) in RECORDINGS {
        let bytes = recording(name);
        let mut without = Viewer::new(SIZE);
        without.feed(&bytes);
        let asked = without.answers().len();
        assert!((name == "vim") == (asked > 0), "{name}: {asked}");
        for length in [1, 13, bytes.len()] {
            let mut screen = Screen::new(SIZE.0, SIZE.1, SCROLLBACK);
            let mut filter = Filter::new(None);
            let mut viewer = Viewer::new(SIZE);
            let mut all = Vec::new();
            for part in bytes.chunks(length) {
                let (out, answers) = pass(&mut filter, &mut screen, part);
                viewer.feed(&out);
                all.extend(answers);
            }
            assert!(viewer.answers().is_empty(), "{:?}", viewer.answers());
            same(&without.state(), &viewer.state(), name);
            let wanted = if name == "vim" { VIM_ASKED } else { "" };
            assert_eq!(all.escape_ascii().to_string(), wanted);
        }
    }
}

/// Where the cursor is after a character that some terminals paint wider, and after a sequence that
/// some print; which version the terminal is; its colours and its other keys; and ten names of
/// terminfo.
const VIM_ASKED: &str = concat!(
    r"\x1b[2;2R\x1b[3;1R\x1b[>0;2600;1c",
    r"\x1b]10;rgb:e5e5/e5e5/e5e5\x07\x1b]11;rgb:0000/0000/0000\x07\x1b[>4;2m",
    r"\x1bP0+r436f\x1b\\\x1bP0+r6b75\x1b\\\x1bP0+r6b64\x1b\\\x1bP0+r6b72\x1b\\\x1bP0+r6b6c\x1b\\",
    r"\x1bP0+r2332\x1b\\\x1bP0+r2334\x1b\\\x1bP0+r2569\x1b\\\x1bP0+r2a37\x1b\\\x1bP0+r6b31\x1b\\",
);

/// The rows of a screen that can be read, without the empty ones at the end.
fn rows(screen: &Screen) -> Vec<String> {
    screen.text(0).lines().map(str::to_string).collect()
}

/// The screen just before the last time that a program prints this, or after all of it.
fn before(name: &str, last: &str) -> Screen {
    let bytes = recording(name);
    let end = bytes
        .windows(last.len())
        .rposition(|some| some == last.as_bytes());
    let mut screen = Screen::new(SIZE.0, SIZE.1, SCROLLBACK);
    screen.feed(&bytes[..end.unwrap_or(bytes.len())]);
    screen
}

#[test]
fn what_an_agent_reads_is_what_a_person_sees() {
    let _turn = alone();
    let vim = before("vim", "\x1b[?1006;1000l");
    assert!(vim.alt() && vim.mode(1002) && vim.mode(1006) && vim.mode(2004));
    assert_eq!(vim.title(), "notes.md + (~) - VIM");
    let seen = rows(&vim);
    let edge = " ".repeat(39);
    assert_eq!(
        seen[0],
        format!("  1 # Notes{edge}|  1 //! Talks to the machines of a fleet.")
    );
    assert!(seen[5].starts_with("  6 xyz- \u{8cc7}\u{6599}\u{306f} nas.example"));

    let htop = before("htop", "\x1b[J\x1b[?12l");
    assert!(htop.alt() && htop.mode(1000) && htop.mode(1006) && !htop.mode(25));
    let seen = rows(&htop);
    assert!(
        seen.iter()
            .any(|row| row.contains("\u{251c}\u{2500} legion 1001"))
    );
    assert!(seen.last().unwrap().starts_with("F1Help"));

    let less = before("less", "\x1b[?1l");
    assert!(less.alt() && less.mode(1));
    assert!(rows(&less)[0].contains("tower warning packet"));

    let mut wide = before("wide", "nothing");
    assert!(!wide.alt());
    assert_eq!(wide.title(), "me@tower: \u{4e16}\u{754c}");
    assert_eq!(wide.cursor(), (29, 24));
    let all = wide.text(ALL);
    assert!(all.starts_with("plain text, then bold italic under curly reverse struck\n"));
    assert!(all.contains("\u{1f469}\u{200d}\u{1f4bb}"), "{all}");
    assert!(all.contains("\u{2502} tower\u{2502} 192.0.2.10   \u{2502}\n"));
    // A line that was broken at the edge comes as one.
    let long = "\u{6f22}\u{5b57}\u{304b}\u{306a}\u{6df7}\u{3058}\u{308a}\u{6587}".repeat(9);
    assert!(all.contains(&format!("\n{long}\nx{long}\n")));
    assert!(!all.chars().any(|c| c.is_control() && c != '\n'));
    wide.resize(41, 12);
    assert!(wide.text(ALL).contains(&format!("\n{long}\nx{long}\n")));
}

/// Numbers without order, the same ones on every machine.
struct Chance(u64);

impl Chance {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % end
    }
}

/// A screen full of words in colours, as of a file that an editor shows.
fn coloured(cols: u16, rows: u16) -> Vec<u8> {
    const WORDS: [&str; 24] = [
        "let", "mut", "screen", "fn", "feed", "bytes", "usize", "self", "match", "Some", "None",
        "return", "columns", "rows", "if", "else", "impl", "pub", "struct", "String", "Vec", "u8",
        "history", "where",
    ];
    const LOOKS: [&str; 8] = [
        "\x1b[34m",
        "\x1b[32m",
        "\x1b[1;35m",
        "\x1b[38;5;208m",
        "\x1b[m",
        "\x1b[36m",
        "\x1b[38;2;106;90;205m",
        "\x1b[90m",
    ];
    let mut chance = Chance(7);
    let mut bytes = Vec::new();
    for row in 1..=rows {
        bytes.extend_from_slice(format!("\x1b[{row}H").as_bytes());
        let mut left = usize::from(cols);
        while left > 0 {
            bytes.extend_from_slice(LOOKS[chance.below(LOOKS.len())].as_bytes());
            let word = format!("{} ", WORDS[chance.below(WORDS.len())]);
            let word = &word[..word.len().min(left)];
            bytes.extend_from_slice(word.as_bytes());
            left -= word.len();
        }
    }
    bytes
}

/// The size of a snapshot, and what it takes on the way.
fn sizes(screen: &Screen) -> (usize, usize) {
    let snapshot = screen.snapshot(0);
    let raw = snapshot.len();
    let mut stream = FrameWriter::new(Vec::new(), Zip::Auto);
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let sent = runtime
        .unwrap()
        .block_on(stream.send(Frame::new(tag::SNAPSHOT, snapshot)));
    sent.unwrap();
    (raw, stream.into_inner().len())
}

#[test]
fn a_full_screen_in_colours_makes_a_small_snapshot() {
    let _turn = alone();
    let mut screen = Screen::new(200, 50, SCROLLBACK);
    screen.feed(&coloured(200, 50));
    assert!(rows(&screen).iter().all(|row| row.len() > 190));
    let (raw, packed) = sizes(&screen);
    println!("200x50 in colours: {raw} bytes, {packed} bytes packed");
    assert!(raw <= 30_000, "{raw} bytes");
    assert!(packed <= 8_000, "{packed} bytes packed");
}

#[test]
fn a_snapshot_always_fits_into_one_frame() {
    let _turn = alone();
    // The largest screen, with another colour and a mark in every cell, and lines above it.
    let mut screen = Screen::new(1024, 256, SCROLLBACK);
    let mut bytes = Vec::new();
    for cell in 0..1024 * 300u32 {
        let [_, red, green, blue] = (cell * 7919).to_be_bytes();
        bytes.extend_from_slice(format!("\x1b[38;2;{red};{green};{blue}ma\u{301}").as_bytes());
    }
    bytes.extend_from_slice(b"\x1b[3;5H");
    screen.feed(&bytes);
    let (raw, _) = sizes(&screen);
    assert!(raw <= MAX_DATA, "{raw} bytes");
    assert!(screen.snapshot(ALL).len() <= MAX_DATA);
    let mut again = Screen::new(1024, 256, SCROLLBACK);
    again.feed(&screen.snapshot(ALL));
    assert_eq!(again.cursor(), (4, 2));
    assert_eq!(again.size(), (1024, 256));
    // An ordinary screen with more above it than fits gets as much as there is room for.
    let mut screen = Screen::new(100, 30, SCROLLBACK);
    for line in 0..60_000 {
        screen.feed(format!("line {line} with a little text behind it\r\n").as_bytes());
    }
    let snapshot = screen.snapshot(ALL);
    assert!((MAX_DATA - 70_000..=MAX_DATA).contains(&snapshot.len()));
    let mut again = Screen::new(100, 30, SCROLLBACK);
    again.feed(&snapshot);
    assert_eq!(rows(&again), rows(&screen));
    let (all, some) = (screen.text(ALL), again.text(ALL));
    assert!(all.ends_with(&some) && some.lines().count() > 10_000);
}

/// What a program can do to fill memory, each again and again.
#[test]
fn nothing_that_a_program_prints_fills_the_memory() {
    let _turn = alone();
    let numbered = |front: &str, back: &str, count: usize| -> Vec<u8> {
        let all: String = (0..count).map(|n| format!("{front}{n}{back}")).collect();
        all.into_bytes()
    };
    let long = |front: &str, text: &str, count: usize| -> Vec<u8> {
        [front, &text.repeat(count)].concat().into_bytes()
    };
    let log = "2027-01-01 10:00:00 tower packet was sent on to the other side";
    let cases: [(&str, Vec<u8>); 20] = [
        ("lines", numbered("", " text\r\n", 300_000)),
        ("lines of a log", numbered(log, "\r\n", 100_000)),
        ("empty and full lines", numbered("\n\n\n", log, 60_000)),
        ("lines of one character", long("", "a\r\n", 600_000)),
        ("empty lines", vec![b'\n'; 600_000]),
        ("a text without an end", long("\x1b]2;", "title", 300_000)),
        ("an image without an end", long("\x1bPq", "~~$-", 300_000)),
        ("one of Kitty", long("\x1b_Ga=T;", "AAAA", 300_000)),
        ("the clipboard", long("\x1b]52;c;", "AAAA", 300_000)),
        ("numbers without an end", long("\x1b[", "1;", 300_000)),
        ("between", long("\x1b", " ", 300_000)),
        ("marks", long("e", "\u{301}", 300_000)),
        (
            "marks in every cell",
            long("", &format!("e{}", "\u{301}".repeat(20)), 20_000),
        ),
        (
            "links",
            numbered(
                "\x1b]8;;http://tower.example/",
                &format!("{}\x07x", "a".repeat(2000)),
                4_000,
            ),
        ),
        ("looks", numbered("\x1b[1;2;3;4;58;5;7;38;5;", "mx", 60_000)),
        ("titles", numbered("\x1b]2;", "\x07\x1b[22t", 60_000)),
        ("keyboards", long("", "\x1b[>1u", 100_000)),
        ("modes", numbered("\x1b[?", "h", 70_000)),
        ("colours", numbered("\x1b]4;", ";#123456\x07", 60_000)),
        ("questions", long("", "\x1b[c\x1b]4;1;?\x07", 60_000)),
    ];
    for (what, bytes) in &cases {
        let start = Instant::now();
        set_memory_cap(1 << 30);
        let before = live_bytes();
        let mut screen = Screen::new(200, 50, SCROLLBACK);
        let mut filter = Filter::new(None);
        let (mut out, mut answers) = (Vec::with_capacity(1 << 20), Vec::new());
        for part in bytes.chunks(64 * 1024) {
            out.clear();
            filter.pass(part, &mut screen, &mut out, &mut answers);
        }
        let most = peak_bytes() - before;
        set_memory_cap(0);
        println!("{what}: {} KiB, {:?}", most / 1024, start.elapsed());
        // The lines above the screen take what they are given and no more. Beside them there are
        // 1 MiB for what passes, the cells of two screens, and the links.
        assert!(most < SCROLLBACK + (2 << 20), "{what} took {most} bytes");
        drop((screen, filter, out, answers));
    }
}

/// Whoever looks may change the size, and can name any numbers, again and again.
#[test]
fn no_change_of_the_size_fills_the_memory() {
    let _turn = alone();
    let sizes = [
        (2, 65_535),
        (65_535, 65_535),
        (3, 65_535),
        (65_535, 1),
        (64, 65_535),
    ];
    for (what, text) in [
        ("nothing", String::new()),
        ("the cursor far below", "\x1b[9999;9999H".to_string()),
        ("short lines", "a\r\n".repeat(5000)),
        ("one long line", "x".repeat(1 << 19)),
        ("wide characters", "\u{4e16}".repeat(1 << 18)),
    ] {
        for editor in ["", "\x1b[?1049h"] {
            set_memory_cap(256 << 20);
            let before = live_bytes();
            let mut screen = Screen::new(80, 24, SCROLLBACK);
            let mut longest = Duration::ZERO;
            for size in sizes {
                screen.feed(text.as_bytes());
                screen.feed(editor.as_bytes());
                let start = Instant::now();
                screen.resize(size.0, size.1);
                longest = longest.max(start.elapsed());
                let (cols, rows) = screen.size();
                assert!(usize::from(cols) * usize::from(rows) <= 1 << 18);
                screen.feed(b"\x1b[?1049l");
            }
            let most = peak_bytes() - before;
            set_memory_cap(0);
            println!("{what}: {} KiB, {longest:?}", most / 1024);
            // Besides the lines above the screen, the largest one a few times: as it was, as it is
            // going to be, and the second one.
            assert!(most < SCROLLBACK + (40 << 20), "{what} took {most} bytes");
        }
    }
}

/// Output that no program would print, made from output that programs did.
#[test]
fn output_that_means_harm_is_taken_for_what_it_is() {
    const BITS: [&str; 40] = [
        "\x1b",
        "\x1b[",
        "\x1b]",
        "\x1bP",
        "\x1b_",
        "\x1b\\",
        "\u{9b}",
        "\u{9d}",
        "\u{9c}",
        "\x07",
        "\x18",
        "\x05",
        "\x1b[6n",
        "\x1b[c",
        "\x1b]11;?\x07",
        "\x1b]52;c;?\x07",
        "\x1b]52;c;aGk=\x07",
        "\x1b[14t",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[999b",
        "\x1b[65535;65535H",
        "\x1b[65535@",
        "\x1b[65535P",
        "\x1b[65535L",
        "\x1b[65535M",
        "\x1b[65535S",
        "\x1b[65535T",
        "\x1b[65535X",
        "\x1b[2;3r",
        "\x1b[?6h",
        "\x1b7",
        "\x1b8",
        "\x1bc",
        "\x1b[!p",
        "\u{4e16}",
        "e\u{301}",
        "\u{1f600}",
        "\x1b]8;;http://a\x07",
        "\x1b#8",
    ];
    let _turn = alone();
    let recorded: Vec<Vec<u8>> = RECORDINGS.iter().map(|(name, _)| recording(name)).collect();
    let mut chance = Chance(20_270_102);
    // A terminal of its own for each thousand, so that the state left by one meets the next.
    for round in 0..200 {
        set_memory_cap(256 << 20);
        let size = (2 + chance.below(60) as u16, 1 + chance.below(20) as u16);
        let mut screen = Screen::new(size.0, size.1, 64 * 1024);
        let mut filter = Filter::new(None);
        let mut viewer = Viewer::new(size);
        let (mut out, mut answers) = (Vec::new(), Vec::new());
        for input in 0..1000 {
            let from = &recorded[chance.below(recorded.len())];
            let start = chance.below(from.len());
            let end = (start + 1 + chance.below(70)).min(from.len());
            let mut bytes = from[start..end].to_vec();
            for _ in 0..1 + chance.below(4) {
                let at = chance.below(bytes.len() + 1);
                match chance.below(6) {
                    0 if at < bytes.len() => bytes[at] ^= 1 << chance.below(8),
                    1 if at < bytes.len() => bytes[at] = chance.below(256) as u8,
                    2 => bytes.truncate(at),
                    3 => {
                        let again = bytes[at..].to_vec();
                        bytes.extend(again);
                    }
                    _ => {
                        let bit = BITS[chance.below(BITS.len())].bytes();
                        bytes.splice(at..at, bit);
                    }
                }
            }
            let what = || format!("round {round}, input {input}: {}", bytes.escape_ascii());
            out.clear();
            answers.clear();
            for part in bytes.chunks(1 + chance.below(200)) {
                let start = out.len();
                let mut new = Vec::new();
                filter.pass(part, &mut screen, &mut new, &mut answers);
                // What goes to the clipboard was named, and nothing else does.
                let mut from = 0;
                for range in filter.clipboard() {
                    viewer.feed(&new[from..range.start]);
                    assert!(viewer.copied().is_empty(), "{}", what());
                    from = range.end;
                }
                viewer.feed(&new[from..]);
                out.extend(new);
                assert!(out.len() >= start);
            }
            assert!(
                viewer.answers().is_empty(),
                "{:?} {}",
                viewer.answers(),
                what()
            );
            assert!(viewer.copied().is_empty(), "{}", what());
            viewer.told.0.lock().unwrap().clear();
            let (cols, rows) = screen.size();
            let cursor = screen.cursor();
            assert!(cursor.0 < cols && cursor.1 < rows, "{}", what());
            assert!(screen.title().len() <= 1024);
            if input % 100 == 99 {
                let snapshot = screen.snapshot(ALL);
                let mut again = Screen::new(cols, rows, 64 * 1024);
                again.feed(&snapshot);
                let (mut one, mut other) = (Viewer::new(screen.size()), Viewer::new(again.size()));
                one.feed(&snapshot);
                other.feed(&again.snapshot(ALL));
                same(&one.state(), &other.state(), &what());
                let text = screen.text(ALL);
                assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
                let size = (1 + chance.below(80) as u16, 1 + chance.below(30) as u16);
                screen.resize(size.0, size.1);
                viewer.term.resize(Size(size.0.max(2), size.1));
            }
        }
        set_memory_cap(0);
    }
}

/// Terminals of other makes read what is against the rules in their own ways. None of them finds a
/// question in what passes, nor a text for the clipboard that was not named.
#[test]
fn no_terminal_of_another_make_answers_what_passes() {
    const BITS: [&[u8]; 133] = [
        b"\x1b",
        b"[",
        b"]",
        b"P",
        b"_",
        b"^",
        b"\\",
        b"\x1b[",
        b"\x1b[",
        b"\x1b[",
        b"\x1b]",
        b"\x1b]",
        b"\x1b]",
        b"\x1b]",
        b"\x1bP",
        b"\x1bP",
        b"\x1b_",
        b"\x1b_",
        b"\x1b^",
        b"\x1b\\",
        b"\x1b\\",
        b"\x07",
        b"\x07",
        b"\x07",
        b"\x18",
        b"\x1a",
        b"\xc2\x9b",
        b"\xc2\x9c",
        b"\xc2\x9d",
        b"\xc2",
        b"\x9c",
        b"\xff",
        b"\x80",
        b"\xe2\x82",
        b"\xef\xbb\xbf",
        b"\xc3\xa9",
        b"\0",
        b"\x01",
        b"\n",
        b"\x7f",
        b"\x05",
        b" ",
        b"0",
        b"00",
        b"000000",
        b"1",
        b"2",
        b"4",
        b"5",
        b"11",
        b"10;",
        b"11;",
        b"4;1;",
        b"52;",
        b"52;c;",
        b"52",
        b"60",
        b"5522;type=",
        b"1337;",
        b"50;",
        b"99;",
        b"21;",
        b"777;",
        b"?",
        b"?",
        b";",
        b";",
        b":",
        b"c;aGk=",
        b"Copy=",
        b"Copy=:aGk=",
        b"ReportCellSize",
        b"p=?",
        b"$q",
        b"P$",
        b"t",
        b" ",
        b"110;",
        b"$",
        b"q",
        b"+q",
        b"m",
        b"@kitty-cmd",
        b"Ga=q",
        b"Ga=T,i=1",
        b"G",
        b",q=2",
        b"Gm=0,q=1",
        b"a=q",
        b"6n",
        b"c",
        b"18t",
        b">",
        b"?2048h",
        b"2048",
        b"65536h",
        b"4294967307",
        // Control characters of the second set as single bytes, and inside of letters.
        b"\x90",
        b"\x98",
        b"\x9a",
        b"\x9b",
        b"\x9d",
        b"\x9e",
        b"\x9f",
        b"\xe4\xb8\x90",
        b"\xe4\xb8\x9a",
        b"\xe4\xb8\x9b",
        b"\xe4\xb8\x9c",
        b"\xe4\xb8\x9f",
        b"\x1b%@",
        b"\x1b%G",
        b"\x1bX",
        b"u",
        b"2u",
        b"p",
        b"+p",
        b"1*y",
        b"<",
        b"=",
        b"'w",
        b"> q",
        b"666;a?",
        b"5380;",
        b"99;c=1;",
        b"i=1:c=1",
        b"Ga=T;AAAA",
        b"Ga=113",
        b"a=T,",
        b",",
        b"\x18B00",
        b"4;a?",
        b"4; ",
        b"]P0000000",
    ];
    let _turn = alone();
    let mut chance = Chance(4_711);
    let mut passed = 0;
    for input in 0..100_000 {
        let mut bytes = Vec::new();
        for _ in 0..2 + chance.below(14) {
            bytes.extend_from_slice(BITS[chance.below(BITS.len())]);
        }
        // Whatever is still open ends here, in every terminal.
        bytes.extend_from_slice(b"\x18\x1b\\\x07.");
        let mut screen = Screen::new(9, 2, 0);
        let mut filter = Filter::new(None);
        let (out, _) = pass(&mut filter, &mut screen, &bytes);
        // What a viewer gets that may not type.
        let mut others = Vec::new();
        let mut from = 0;
        for range in filter.clipboard() {
            others.extend_from_slice(&out[from..range.start]);
            from = range.end;
        }
        others.extend_from_slice(&out[from..]);
        passed += others.iter().filter(|&&byte| byte == 0x1b).count();
        for (name, reader) in makes::MAKES {
            let what = || {
                let (bytes, out) = (bytes.escape_ascii(), out.escape_ascii());
                format!("{name}, input {input}: {bytes} became {out}")
            };
            assert_eq!(makes::does(reader, &others), [], "{}", what());
            let all = makes::does(reader, &out);
            let answers = all.iter().any(|one| matches!(one, makes::Does::Answers(_)));
            assert!(!answers, "{all:?} {}", what());
        }
        // Nor does it look as if `rz` were asking for a file.
        let asks_for_file = makes::find(&out, b"\x18B0").is_some();
        assert!(!asks_for_file, "{}", bytes.escape_ascii());
    }
    // Most of it is no question, and is still there.
    assert!(passed > 100_000, "{passed}");
}

/// The readers of the test above see what these terminals are known to see.
#[test]
fn terminals_of_other_makes_read_in_their_own_ways() {
    for (bytes, who) in [
        (
            &b"\x1b]11;?\x07"[..],
            "kitty xterm xterm.js st urxvt ghostty mlterm",
        ),
        (
            b"\x1b]0000000011;?\x07",
            "xterm xterm.js st urxvt ghostty mlterm",
        ),
        (b"\x1b]4294967307;#111;?\x07", "xterm urxvt"),
        (b"\x1b] 11;?\x07", "st mlterm"),
        (b"\x1b]52c;?\x07", "kitty xterm st mlterm"),
        (b"\x1b]1\xff1;?\x07", "xterm xterm.js"),
        (b"\x1b]11;?\x00x\x07", "xterm st mlterm"),
        (b"\x1b]11;\x18;?\x07", "kitty mlterm"),
        (b"\x1b]11;\xc2\x9c;?\x07", "kitty xterm ghostty mlterm"),
        (b"\x1b]11;?\x1b[m", "xterm xterm.js st ghostty"),
        (b"\x1b]11;\x80\x07", "urxvt"),
        (
            b"\x1b]110;;?\x07",
            "kitty xterm xterm.js st urxvt ghostty mlterm",
        ),
        (b"\xc2\x9b6n", "xterm.js st"),
        (b"\x1b[?:2048h", "kitty urxvt ghostty"),
        (b"\x1b[\n>18t", "urxvt"),
        (
            b"\x1b[6$n",
            "kitty xterm xterm.js st urxvt ghostty mlterm putty",
        ),
        (b"\x1b[1$8t", "urxvt putty"),
        (b"\x1b[\x186n", "st urxvt mlterm putty"),
        (b"\x1b[6\x18n", "urxvt mlterm putty"),
        (b"\x1b[6 $n", "xterm xterm.js st urxvt mlterm"),
        (b"\x1b[6\x1b7n", "urxvt"),
        (b"\x1b\x18[6n", "st mlterm putty"),
        (
            b"\x1b[?2048;1h",
            "kitty xterm xterm.js st urxvt ghostty mlterm putty",
        ),
        (
            b"\x1b[65536h",
            "kitty xterm xterm.js st urxvt ghostty mlterm putty",
        ),
        (b"\x1bP$qm\x07", "kitty"),
        (b"\x1bP1$qm\x1b\\", "xterm xterm.js st ghostty mlterm"),
        (b"\x1bP1$t0\x1b\\", ""),
        (b"\x1bP$t\x1b\\", "kitty xterm xterm.js st ghostty mlterm"),
        (b"\x1b[6 5n", ""),
        (b"\x1b[1:8t", "urxvt"),
        (
            b"\x1b]99;p=?;\x07",
            "kitty xterm xterm.js st urxvt ghostty mlterm",
        ),
        // Single bytes of the second set, by themselves and inside of letters.
        (b"\x1bPz\x9b6n\x1b\\", "ghostty"),
        (b"\x1b_z\xe4\xb8\x9b6n\x1b\\", "ghostty"),
        (b"\x1b[1\x9b6n", "ghostty putty"),
        (b"\x90$qm\x1b\\", "mlterm"),
        (b"\x9b6n", ""),
        (b"\x1b]2;\xe4\xb8\x9b6n\x07", ""),
        (b"\x1b%@\xe4\xb8\x9a", "st"),
        (b"\x1b%@\x1b%G\xe4\xb8\x9a", ""),
        (b"\x1b[6un", "xterm"),
        (b"\x1b[un", ""),
        (b"\x1bP?$qm\x1b\\", "mlterm"),
        (b"\x1b^Gi=1,a=q;AAAA\x1b\\", "ghostty"),
        (b"\x1bXGi=1,a=q;AAAA\x1b\\", "ghostty"),
        (
            b"\x1b_Ga=T;AAAA\x1b\\",
            "kitty xterm xterm.js st ghostty mlterm",
        ),
        (
            b"\x1b_Gi=1,,q=2;AAAA\x1b\\",
            "kitty xterm xterm.js st ghostty mlterm",
        ),
        (b"\x1b_Gi=1,q=2;AAAA\x1b\\", ""),
        (
            b"\x1b[<0c",
            "kitty xterm xterm.js st urxvt ghostty mlterm putty",
        ),
        (
            b"\x1b[?6p",
            "kitty xterm xterm.js st urxvt ghostty mlterm putty",
        ),
        // The character before the question mark is lost, but only behind the first number.
        (b"\x1b]4;a?\x07", "putty"),
        (b"\x1b]4; ?\x1b\\", "putty"),
        (b"\x1b]4;1;a?\x07", ""),
        (b"\x1b]5;a?\x07", ""),
        (b"\x1b]4;1\x1a;?\x1b(\\", "putty"),
        (
            b"\x1b]P000000\x1b[5n\x07",
            "xterm xterm.js st urxvt ghostty mlterm",
        ),
        (
            b"\x1b]2;?\x07\x1b]99;;p=?\x07\x1b[31mtext\x1b_Ga=T,q=2;AA\x1b\\",
            "",
        ),
    ] {
        let answer: Vec<&str> = makes::MAKES
            .iter()
            .filter(|(_, reader)| !makes::does(*reader, bytes).is_empty())
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(answer.join(" "), who, "{}", bytes.escape_ascii());
    }
}

/// Each of them changes about as many cells as the screen has, whatever number it carries.
#[test]
fn no_sequence_takes_long() {
    let _turn = alone();
    let text = "x".repeat(1024 * 256);
    for sequence in [
        "\x1b[2J",
        "\x1b[41m\x1b[2J\x1b[m\x1b[2J",
        "\x1b[3J",
        "\x1b#8",
        "\x1bc",
        "a\x1b[65535b",
        "\u{4e16}\x1b[65535b",
        "\x1b[65535S",
        "\x1b[H\x1b[65535T",
        "\x1b[H\x1b[65535L",
        "\x1b[H\x1b[65535M",
        "\x1b[H\x1b[65535@",
        "\x1b[H\x1b[65535P",
        "\x1b[H\x1b[65535X",
        "\x1b[H\x1b[65535I",
        "\x1b[65535Z",
        "\x1b[H\x1b[65535B",
        "\x1b[?1049h\x1b[?1049l",
        "\x1b[?5W",
        "\x1b[65535;65535H",
        "\x1b[1;65535r",
        "\x1b[?3h",
    ] {
        let mut screen = Screen::new(1024, 256, SCROLLBACK);
        screen.feed(text.as_bytes());
        let start = Instant::now();
        for _ in 0..4 {
            screen.feed(sequence.as_bytes());
        }
        let each = start.elapsed() / 4;
        println!("{sequence:?} {each:?}");
        // Far more than any of them takes, and far less than one that is done so many times.
        assert!(each < Duration::from_secs(5), "{sequence:?} took {each:?}");
    }
}

/// An agent may ask for all the lines again and again while a program prints.
#[test]
fn no_lines_take_long_to_read() {
    let _turn = alone();
    for (what, size, bytes) in [
        ("empty lines", (80, 24), vec![b'\n'; 600_000]),
        ("empty wide lines", (1000, 1), vec![b'\n'; 100_000]),
        ("short lines", (80, 24), b"ab\r\n".repeat(400_000)),
        (
            "coloured lines",
            (80, 24),
            b"\x1b[31mab\x1b[m\r\n".repeat(300_000),
        ),
        (
            "hidden lines",
            (80, 24),
            "\x1b[8m\u{4e16}\r\n".repeat(300_000).into_bytes(),
        ),
        (
            "one long line",
            (1000, 1),
            "\u{4e16} a".repeat(1 << 20).into_bytes(),
        ),
    ] {
        let mut screen = Screen::new(size.0, size.1, SCROLLBACK);
        screen.feed(&bytes);
        let start = Instant::now();
        let text = screen.text(ALL);
        let took = start.elapsed();
        println!("{what}: {} bytes, {took:?}", text.len());
        // Far more than any of them takes, and far less than painting each line again.
        assert!(took < Duration::from_secs(3), "{what} took {took:?}");
    }
}

/// Says how fast output is taken, with the questions taken out of it.
#[test]
#[ignore = "a measurement; run in --release with --ignored --nocapture"]
fn speed() {
    let _turn = alone();
    let log: String = (0..2_000)
        .map(|n| format!("2027-01-01 10:{:02}:{:02} tower packet {n} from 192.0.2.{} was sent on to the other side\r\n", n / 60 % 60, n % 60, n % 250))
        .collect();
    let wide = "\u{4e16}\u{754c} and \u{1f600} in a line with \u{e9}\r\n".repeat(5000);
    for (what, bytes) in [
        ("lines of text", log.into_bytes()),
        ("words in colours", coloured(200, 50)),
        ("vim", recording("vim")),
        ("htop", recording("htop")),
        ("less", recording("less")),
        ("wide characters", wide.into_bytes()),
        (
            "an image",
            [b"\x1bPq".to_vec(), vec![b'~'; 1 << 20], b"\x1b\\".to_vec()].concat(),
        ),
    ] {
        for filtered in [false, true] {
            let mut screen = Screen::new(200, 50, SCROLLBACK);
            let mut filter = Filter::new(None);
            let (mut out, mut answers) = (Vec::new(), Vec::new());
            let (start, mut done) = (Instant::now(), 0);
            while start.elapsed() < Duration::from_secs(1) {
                for part in bytes.chunks(64 * 1024) {
                    if filtered {
                        out.clear();
                        answers.clear();
                        filter.pass(part, &mut screen, &mut out, &mut answers);
                    } else {
                        screen.feed(part);
                    }
                }
                done += bytes.len();
            }
            let speed = done as f64 / start.elapsed().as_secs_f64() / 1e6;
            let how = if filtered {
                "filter and screen"
            } else {
                "screen"
            };
            println!("{what}, {how}: {speed:.0} MB/s");
        }
    }
}
