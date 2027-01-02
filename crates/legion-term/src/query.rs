//! Questions of a program to its terminal, such as where the cursor stands. The holder answers them
//! itself, so that each is answered once, however many look.
//!
//! Terminals give many such answers. Every question that is known to get one from some terminal is
//! taken out here. If there is no good answer, the program gets none, as from a terminal that does
//! not know the question. Everything else passes as it came, and so do images.

use std::fmt;
use std::ops::Range;

use legion_wire::hold::Colors;

use crate::screen::Screen;
use crate::screen::scan::{self, Kind, Piece, Scan};
use crate::screen::sequence::{self, Csi, INTRODUCER};

/// The longest text that a program may put on the clipboard, with the sequence around it.
pub const CLIPBOARD: usize = 100 * 1024;

/// How many bytes of answers may wait for the program to read them. One that only asks would
/// otherwise fill the memory of the holder.
const WAITING: usize = 64 * 1024;

/// What a program is told if no viewer has said which colours it has.
const COLORS: Colors = Colors {
    fg: [0xe5, 0xe5, 0xe5],
    bg: [0, 0, 0],
};

/// A terminal of the VT200 family with colours. Nothing else of it is certain, since anyone may
/// look.
const ATTRIBUTES: &str = "\x1b[?62;22c";

/// Win32 input mode, which ConPTY asks for. Keys would arrive in a form that no program behind it
/// needs, and that the viewer cannot read.
const WIN32_INPUT: u16 = 9001;
/// Reports of the size in the stream. Every viewer's terminal would send one at once.
const SIZE_REPORTS: u16 = 2048;

/// A single control character that asks for a name that somebody once wrote into the terminal.
const CALL: u8 = 0x05;
/// Those that end a sequence without any effect.
const CANCELS: [u8; 2] = [0x18, 0x1a];

/// Takes the questions out of the output of a program.
pub struct Filter {
    colors: Option<Colors>,
    /// Questions are answered here. If not, whoever looks does it.
    answers: bool,
    /// The program runs behind ConPTY.
    windows: bool,
    scan: Scan,
    /// What becomes of the long sequence that we are in.
    long: Long,
    /// A text for the clipboard whose end has not come.
    held: Vec<u8>,
    /// What passed last was the start of a sequence that the program broke off.
    broken: bool,
    /// How much of the output the screen has seen, within one call.
    fed: usize,
    clipboard: Vec<Range<usize>>,
}

/// Not what it holds, which can be a secret on its way to the clipboard.
impl fmt::Debug for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Filter")
            .field("colors", &self.colors)
            .field("answers", &self.answers)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Long {
    Pass,
    Drop,
    Hold,
}

/// What becomes of a whole sequence.
#[derive(PartialEq, Eq)]
enum Fate {
    Pass,
    /// Nothing of it passes but this.
    Replace(Vec<u8>),
}

/// A question without anything else in it.
const TAKEN: Fate = Fate::Replace(Vec::new());

impl Filter {
    /// A filter for a terminal with these colours, or the usual ones.
    pub fn new(colors: Option<Colors>) -> Filter {
        Filter {
            colors,
            answers: true,
            windows: cfg!(windows),
            scan: Scan::default(),
            long: Long::Pass,
            held: Vec::new(),
            broken: false,
            fed: 0,
            clipboard: Vec::new(),
        }
    }

    /// A filter for a program that an ssh client has started. That client has one terminal, which
    /// answers by itself, so every byte passes. Only on Windows the switch to win32 input mode is
    /// taken out, which comes from Windows and not from the program.
    pub fn for_ssh() -> Filter {
        Filter {
            answers: false,
            ..Filter::new(None)
        }
    }

    /// The colours it answers with.
    pub fn colors(&self) -> Option<Colors> {
        self.colors
    }

    /// From now on it answers with these colours, which are those of another viewer.
    pub fn set_colors(&mut self, colors: Option<Colors>) {
        self.colors = colors;
    }

    /// Passes output on to `out` without the questions in it, and puts the answers, which are input
    /// of the program, into `answers`. A question may be cut anywhere between two calls.
    ///
    /// The screen takes what passes here, and must not be fed with it again: a question about the
    /// cursor is answered from the text in front of it, which may have come in the same read.
    pub fn pass(
        &mut self,
        bytes: &[u8],
        screen: &mut Screen,
        out: &mut Vec<u8>,
        answers: &mut Vec<u8>,
    ) {
        self.clipboard.clear();
        if !self.answers && !self.windows {
            out.extend_from_slice(bytes);
            screen.feed(bytes);
            return;
        }
        // The pieces borrow from it, and nothing below needs it.
        let mut scan = std::mem::take(&mut self.scan);
        let mut input = bytes;
        self.fed = out.len();
        while let Some(piece) = scan.next(&mut input) {
            self.piece(&piece, screen, out, answers);
            screen.take(&piece, &out[self.fed..]);
            self.fed = out.len();
        }
        self.scan = scan;
    }

    /// Lets go what was held back because its end had not come, once the program has ended. Only an
    /// ssh client gets it, for whom every byte counts. Half a sequence means nothing to a terminal.
    pub fn finish(&mut self, screen: &mut Screen, out: &mut Vec<u8>) {
        self.clipboard.clear();
        let rest = self.scan.finish();
        if !self.answers {
            screen.feed(&rest);
            out.extend_from_slice(&rest);
        }
    }

    /// Where in `out` the last call of [`Filter::pass`] has put texts for the clipboard. Only who
    /// may type into the terminal should get them.
    pub fn clipboard(&self) -> &[Range<usize>] {
        &self.clipboard
    }

    fn piece(
        &mut self,
        piece: &Piece<'_>,
        screen: &mut Screen,
        out: &mut Vec<u8>,
        answers: &mut Vec<u8>,
    ) {
        match *piece {
            Piece::Plain(text) => {
                // Half a character must not grow together with what stands behind a question.
                self.broken = self.answers && scan::whole(text) != text.len();
                self.emit(text, out);
            }
            Piece::Whole(kind, raw) => self.whole(kind, raw, screen, out, answers),
            Piece::Broken(Some(kind), raw) if self.answers => {
                self.broken_off(kind, raw, screen, out);
            }
            Piece::Broken(_, raw) => {
                match self.long {
                    Long::Pass => {
                        self.emit(raw, out);
                        self.broken = is_open(raw);
                    }
                    Long::Hold | Long::Drop => self.end_broken(out),
                }
                self.forget();
            }
            Piece::Begin(kind, raw) => {
                self.long = self.long_fate(kind, raw);
                if self.long == Long::Pass {
                    self.end_unseen(raw, out);
                    self.broken = false;
                }
                self.more(raw, out);
            }
            Piece::More(raw) => self.more(raw, out),
            Piece::End(raw) => {
                self.more(raw, out);
                match self.long {
                    Long::Pass => {}
                    Long::Hold => {
                        let whole = std::mem::take(&mut self.held);
                        self.whole(Kind::Osc, &whole, screen, out, answers);
                    }
                    Long::Drop => self.end_broken(out),
                }
                self.forget();
            }
        }
    }

    fn whole(
        &mut self,
        kind: Kind,
        raw: &[u8],
        screen: &mut Screen,
        out: &mut Vec<u8>,
        answers: &mut Vec<u8>,
    ) {
        let apart = sequence::apart(kind, raw);
        let sequence = apart.as_ref().map_or(raw, |(_, rest)| rest);
        let controls = apart.as_ref().map_or(&[][..], |(controls, _)| controls);
        if !controls.is_empty() && self.fate(kind, sequence, screen, &mut Vec::new()) != Fate::Pass
        {
            // They work before the sequence does, so an answer may depend on them.
            self.obey(controls, screen, out);
            self.whole(kind, sequence, screen, out, answers);
            return;
        }
        match self.fate(kind, sequence, screen, answers) {
            Fate::Pass if self.answers && is_clipboard(kind, sequence) => {
                // Some viewers will not get it, and what is around it must not join for them.
                self.end_broken(out);
                let start = out.len();
                self.emit(raw, out);
                self.clipboard.push(start..out.len());
            }
            Fate::Pass => {
                self.end_unseen(raw, out);
                self.emit(raw, out);
            }
            Fate::Replace(rest) if rest.is_empty() => self.end_broken(out),
            Fate::Replace(rest) => out.extend_from_slice(&rest),
        }
        self.broken = false;
    }

    /// The start of a sequence that something else broke off. Terminals forget it, but for some
    /// that take a text for whole then, so nothing of it may be a question, or a text for the
    /// clipboard.
    fn broken_off(&mut self, kind: Kind, raw: &[u8], screen: &mut Screen, out: &mut Vec<u8>) {
        let apart = sequence::apart(kind, raw);
        let controls = apart.as_ref().map_or(&[][..], |(controls, _)| controls);
        let mut whole = apart.as_ref().map_or(raw, |(_, rest)| rest).to_vec();
        let is_text = !matches!(kind, Kind::Escape | Kind::Csi);
        whole.extend_from_slice(b"\x1b\\");
        let asks = is_text
            && (is_clipboard(kind, &whole)
                || self.fate(kind, &whole, screen, &mut Vec::new()) != Fate::Pass);
        if asks {
            self.obey(controls, screen, out);
        } else {
            self.end_unseen(raw, out);
            self.emit(raw, out);
            self.broken = is_open(raw);
        }
    }

    /// Passes on the control characters that stood in a sequence of which nothing passes.
    fn obey(&mut self, controls: &[u8], screen: &mut Screen, out: &mut Vec<u8>) {
        self.end_broken(out);
        let all = controls.iter().copied();
        out.extend(all.filter(|&byte| byte != CALL && !CANCELS.contains(&byte)));
        screen.feed(&out[self.fed..]);
        self.fed = out.len();
    }

    /// A question that is taken out would have ended the broken sequence before it. This does it
    /// too, or else the text behind the question would go on with that sequence.
    fn end_broken(&mut self, out: &mut Vec<u8>) {
        if std::mem::take(&mut self.broken) {
            out.push(CANCELS[0]);
        }
    }

    /// Not every terminal knows the characters of the second set. Others would go on with the
    /// broken sequence before one of them, and so read another one than we did.
    fn end_unseen(&mut self, raw: &[u8], out: &mut Vec<u8>) {
        if self.answers && raw.first() == Some(&0xc2) {
            self.end_broken(out);
        }
    }

    /// Passes bytes on. A call becomes a zero, which terminals ignore wherever it stands. Without
    /// anything there, the bytes beside it could make a control character together.
    fn emit(&self, bytes: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(bytes);
        if self.answers && bytes.contains(&CALL) {
            let calls = out[start..].iter_mut().filter(|byte| **byte == CALL);
            calls.for_each(|byte| *byte = 0);
        }
    }

    fn more(&mut self, raw: &[u8], out: &mut Vec<u8>) {
        match self.long {
            Long::Pass => self.emit(raw, out),
            Long::Hold if self.held.len() + raw.len() <= CLIPBOARD => {
                self.held.extend_from_slice(raw);
            }
            Long::Hold | Long::Drop => {
                self.held = Vec::new();
                self.long = Long::Drop;
            }
        }
    }

    /// The long sequence is over.
    fn forget(&mut self) {
        self.long = Long::Pass;
        self.held = Vec::new();
    }

    /// Images are long, and texts for the clipboard. A question is not. What might be one and is
    /// longer than we can look at passes nowhere.
    fn long_fate(&self, kind: Kind, raw: &[u8]) -> Long {
        if !self.answers {
            return Long::Pass;
        }
        let apart = sequence::apart(kind, raw);
        let raw = apart.as_ref().map_or(raw, |(_, rest)| rest);
        let body = raw.get(INTRODUCER..).unwrap_or_default();
        match kind {
            Kind::Osc => match sequence::first_part(body) {
                (number, Some(_)) => match sequence::decimal(number) {
                    Some(52) => Long::Hold,
                    Some(4 | 5 | 10..=19 | 21 | 22 | 50 | 60 | 61 | 99 | 5522) => Long::Drop,
                    _ => Long::Pass,
                },
                // So far it may still become any of them.
                (_, None) => Long::Drop,
            },
            Kind::Dcs if request(body).is_some() || request_kind(body).len() < 2 => Long::Drop,
            Kind::Apc if is_image_question(body) || sequence::first_part(body).1.is_none() => {
                Long::Drop
            }
            Kind::Csi | Kind::Escape => Long::Drop,
            _ => Long::Pass,
        }
    }

    fn fate(&self, kind: Kind, raw: &[u8], screen: &Screen, answers: &mut Vec<u8>) -> Fate {
        if kind == Kind::Csi {
            if !may_matter(raw) {
                return Fate::Pass;
            }
            let csi = Csi::read(raw);
            if (csi.mark, csi.between[0]) == (b'?', 0) && matches!(csi.last, b'h' | b'l') {
                return self.modes(raw, &csi);
            }
            if !self.answers {
                return Fate::Pass;
            }
            return match csi_answer(&csi, self, screen) {
                Some(answer) => {
                    // Nobody is asked by a sequence that is wrong. Some terminal may still think so.
                    if csi.sound {
                        put(&answer, answers);
                    }
                    TAKEN
                }
                None => Fate::Pass,
            };
        }
        if !self.answers {
            return Fate::Pass;
        }
        match kind {
            Kind::Escape if matches!(raw, [0x1b, b'Z'] | [0xc2, 0x9a]) => {
                put(ATTRIBUTES, answers);
                TAKEN
            }
            Kind::Osc => self.osc(raw, screen, answers),
            Kind::Dcs => match request(sequence::text(raw).0) {
                Some((b"$q", what)) => {
                    put(&setting(what, screen), answers);
                    TAKEN
                }
                Some((kind, names)) => {
                    // None of the names of terminfo means anything here.
                    let sound = names.len() <= 512
                        && names
                            .iter()
                            .all(|byte| byte.is_ascii_hexdigit() || *byte == b';');
                    let names = match std::str::from_utf8(names) {
                        Ok(names) if sound => names,
                        _ => "",
                    };
                    let last = if kind == b"+q" { 'r' } else { 'R' };
                    put(&format!("\x1bP0+{last}{names}\x1b\\"), answers);
                    TAKEN
                }
                None => Fate::Pass,
            },
            Kind::Apc if is_image_question(sequence::text(raw).0) => TAKEN,
            _ => Fate::Pass,
        }
    }

    /// Takes out the modes that must not reach a viewer.
    fn modes(&self, raw: &[u8], csi: &Csi) -> Fate {
        let out = |mode: u16| {
            (self.windows && mode == WIN32_INPUT) || (self.answers && mode == SIZE_REPORTS)
        };
        if !csi.groups().any(|group| out(group[0])) {
            return Fate::Pass;
        }
        let kept: Vec<String> = csi
            .groups()
            .filter(|group| !out(group[0]))
            .map(|group| group[0].to_string())
            .collect();
        // One that is wrong has no effect, so nothing of it has to be kept.
        if kept.is_empty() || !csi.sound {
            return TAKEN;
        }
        let mut rest = raw[..INTRODUCER].to_vec();
        rest.extend_from_slice(format!("?{}{}", kept.join(";"), char::from(csi.last)).as_bytes());
        Fate::Replace(rest)
    }

    fn osc(&self, raw: &[u8], screen: &Screen, answers: &mut Vec<u8>) -> Fate {
        let (body, end) = sequence::text(raw);
        let (number, rest) = sequence::first_part(body);
        let (Some(number), Some(rest)) = (sequence::decimal(number), rest) else {
            return Fate::Pass;
        };
        // The answer ends as the question does.
        let close = if end == b"\x07" { "\x07" } else { "\x1b\\" };
        let has = |part: &[u8]| rest.windows(part.len()).any(|some| some == part);
        let mut kept = Vec::new();
        let mut keep = |text: &[u8]| {
            kept.extend_from_slice(&raw[..INTRODUCER]);
            kept.extend_from_slice(text);
            kept.extend_from_slice(end);
        };
        let question = match number {
            4 | 5 => {
                let parts: Vec<&[u8]> = rest.split(|&byte| byte == b';').collect();
                let mut others = Vec::new();
                for pair in parts.chunks(2) {
                    let [index, b"?"] = pair else {
                        others.push(pair.join(&b';'));
                        continue;
                    };
                    let index = sequence::decimal(index).filter(|index| *index < 256);
                    if let (4, Some(index)) = (number, index) {
                        let color = text_of(self.palette(index as u16, screen));
                        put(&format!("\x1b]4;{index};{color}{close}"), answers);
                    }
                }
                let asked = others.len() < parts.chunks(2).len();
                if asked && !others.is_empty() {
                    keep(&[format!("{number};").as_bytes(), &others.join(&b';')].concat());
                }
                asked
            }
            // The second colour is the one of the next number, and so on.
            10..=19 if rest.split(|&byte| byte == b';').any(|part| part == b"?") => {
                for (number, part) in (number..=19).zip(rest.split(|&byte| byte == b';')) {
                    if part != b"?" {
                        if !part.is_empty() {
                            keep(&[format!("{number};").as_bytes(), part].concat());
                        }
                    } else if let Some(color) = self.color(number as u16, screen) {
                        put(&format!("\x1b]{number};{}{close}", text_of(color)), answers);
                    }
                }
                true
            }
            // What is on a viewer's clipboard is none of the program's business. An empty answer
            // says so at once; without one it would wait.
            52 if sequence::first_part(rest)
                .1
                .is_some_and(|text| text.starts_with(b"?")) =>
            {
                let which: String = sequence::first_part(rest)
                    .0
                    .iter()
                    .filter(|byte| b"cpqs01234567".contains(byte))
                    .take(12)
                    .map(|&byte| char::from(byte))
                    .collect();
                put(&format!("\x1b]52;{which};{close}"), answers);
                true
            }
            21 => has(b"?"),
            22 => rest.starts_with(b"?"),
            50 => has(b"?"),
            60 | 61 => true,
            99 => has(b"p=?"),
            1337 => [
                &b"ReportCellSize"[..],
                b"ReportVariable",
                b"RequestUpload",
                b"Capabilities",
            ]
            .iter()
            .any(|name| rest.starts_with(name)),
            5522 => has(b"type=read"),
            // Titles and notices, which may be just that.
            0..=3 | 9 | 30 | 777 => false,
            _ => rest == b"?",
        };
        if question {
            Fate::Replace(kept)
        } else {
            Fate::Pass
        }
    }

    /// The colours of text, of what is behind it, and of the cursor. Nothing is known of others.
    fn color(&self, number: u16, screen: &Screen) -> Option<[u8; 3]> {
        let colors = self.colors.unwrap_or(COLORS);
        let usual = match number {
            10 | 12 => colors.fg,
            11 => colors.bg,
            _ => return None,
        };
        Some(screen.color(number).unwrap_or(usual))
    }

    fn palette(&self, index: u16, screen: &Screen) -> [u8; 3] {
        screen.palette(index).unwrap_or_else(|| usual_color(index))
    }
}

/// Answers, unless too much waits already.
fn put(answer: &str, answers: &mut Vec<u8>) {
    if answers.len() + answer.len() <= WAITING {
        answers.extend_from_slice(answer.as_bytes());
    }
}

/// A colour as terminals write it, with four digits for each part.
fn text_of([red, green, blue]: [u8; 3]) -> String {
    format!("rgb:{red:02x}{red:02x}/{green:02x}{green:02x}/{blue:02x}{blue:02x}")
}

/// The colours of xterm. Nearly all terminals have the last 240 of them.
fn usual_color(index: u16) -> [u8; 3] {
    const FIRST: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 0, 0],
        [0, 205, 0],
        [205, 205, 0],
        [0, 0, 238],
        [205, 0, 205],
        [0, 205, 205],
        [229, 229, 229],
        [127, 127, 127],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [92, 92, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let index = usize::from(index.min(255));
    if index < 16 {
        FIRST[index]
    } else if index < 232 {
        let index = index - 16;
        [index / 36, index / 6 % 6, index % 6].map(|level| LEVELS[level])
    } else {
        // Up to 238.
        [(8 + (index - 232) * 10) as u8; 3]
    }
}

/// Whether a sequence `ESC [` may be one that is looked at here. Most are about colours and the
/// cursor, which their last character shows.
fn may_matter(raw: &[u8]) -> bool {
    match raw.last() {
        Some(b'm') => raw.contains(&b'?'),
        Some(last) => !b"ABCDEFGHJKLMPXadefgr".contains(last),
        None => false,
    }
}

/// The answer to a sequence `ESC [`, which may be empty, or `None` if it is no question.
fn csi_answer(csi: &Csi, filter: &Filter, screen: &Screen) -> Option<String> {
    let number = csi.number(0);
    let (row, column) = screen.counted_cursor();
    let (cols, rows) = screen.size();
    Some(match (csi.mark, csi.between[0], csi.last) {
        (0, 0, b'n') => match number {
            5 => "\x1b[0n".to_string(),
            6 => format!("\x1b[{row};{column}R"),
            _ => String::new(),
        },
        (b'?', 0, b'n') => match number {
            6 => format!("\x1b[?{row};{column}R"),
            // No printer, no keys of the user's own, an ordinary keyboard, no locator, and the
            // memory is fine.
            15 => "\x1b[?13n".to_string(),
            25 => "\x1b[?20n".to_string(),
            26 => "\x1b[?27;1;0;0n".to_string(),
            53 | 55 => "\x1b[?50n".to_string(),
            75 => "\x1b[?70n".to_string(),
            // Whether the colours are dark or light.
            996 => {
                let [red, green, blue] = filter.color(11, screen)?.map(u32::from);
                let light = red * 299 + green * 587 + blue * 114 > 127_500;
                format!("\x1b[?997;{}n", if light { 2 } else { 1 })
            }
            _ => String::new(),
        },
        (0 | b'>' | b'=', 0, b'c') if number != 0 => String::new(),
        (0, 0, b'c') => ATTRIBUTES.to_string(),
        // What `alacritty` says of itself. Programs know it, and expect of it about what the screen
        // here can do.
        (b'>', 0, b'c') => "\x1b[>0;2600;1c".to_string(),
        (b'=', 0, b'c') => "\x1bP!|00000000\x1b\\".to_string(),
        (b'>', 0, b'q') if number == 0 => {
            format!("\x1bP>|legion {}\x1b\\", env!("CARGO_PKG_VERSION"))
        }
        (b'>', 0, b'q') => String::new(),
        (mark @ (0 | b'?'), b'$', b'p') => {
            let (mark, state) = match mark {
                0 => ("", screen.ansi_mode(number)),
                _ => ("?", screen.mode_state(number)),
            };
            let state = match state {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            };
            format!("\x1b[{mark}{number};{state}$y")
        }
        (b'?', 0, b'u') => format!("\x1b[?{}u", screen.keyboard()),
        (b'?', 0, b'm') if number == 4 => format!("\x1b[>4;{}m", screen.other_keys()),
        (b'?', 0, b'm') => String::new(),
        (0, 0, b't') => match number {
            11 => "\x1b[1t".to_string(),
            18 => format!("\x1b[8;{rows};{cols}t"),
            19 => format!("\x1b[9;{rows};{cols}t"),
            // Never the title: a program can write one that reads like a command.
            20 => "\x1b]L\x1b\\".to_string(),
            21 => "\x1b]l\x1b\\".to_string(),
            // Sizes in pixels, which differ from viewer to viewer.
            13..=16 => String::new(),
            _ => return None,
        },
        (0, 0, b'x') if number < 2 => format!("\x1b[{};1;1;128;128;1;0x", number + 2),
        (0, 0, b'x') => String::new(),
        // No images for programs that ask first.
        (b'?', 0, b'S') => format!("\x1b[?{number};3;0S"),
        // Checksums, the state of everything at once, the place of a locator, and the like.
        (0, b'*', b'y')
        | (0, b'$', b'w' | b'u')
        | (0, b'&', b'u' | b'x')
        | (0, b'"', b'v')
        | (0, b'\'', b'|')
        | (0, b'+', b'x')
        | (0, b'#', b'R' | b'S') => String::new(),
        _ => return None,
    })
}

/// The answer to a question for one setting, as the sequence that sets it.
fn setting(what: &[u8], screen: &Screen) -> String {
    let value = match what {
        b"m" => screen.looks(),
        b"r" => {
            let (top, bottom) = screen.margins();
            format!("{top};{bottom}")
        }
        b" q" => screen.cursor_style().to_string(),
        b"\"p" => "62;1".to_string(),
        _ => return "\x1bP0$r\x1b\\".to_string(),
    };
    // All of them are plain characters.
    format!("\x1bP1$r{value}{}\x1b\\", String::from_utf8_lossy(what))
}

/// A question in a text `ESC P`: its kind, and what it is about.
fn request(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let (kind, what) = request_kind(body).split_at_checked(2)?;
    matches!(kind, b"$q" | b"+q" | b"+Q").then_some((kind, what))
}

/// What comes after the numbers.
fn request_kind(body: &[u8]) -> &[u8] {
    let numbers = body.iter().take_while(|byte| matches!(byte, b'0'..=b';'));
    &body[numbers.count()..]
}

/// A program that wants to know whether images of Kitty can be shown sends a small one to try.
fn is_image_question(body: &[u8]) -> bool {
    let (settings, _) = sequence::first_part(body);
    settings.strip_prefix(b"G").is_some_and(|settings| {
        settings
            .split(|&byte| byte == b',')
            .any(|one| one == b"a=q")
    })
}

/// Whether a broken sequence still waits for its end. Otherwise it was cancelled.
fn is_open(raw: &[u8]) -> bool {
    raw.last().is_none_or(|last| !CANCELS.contains(last))
}

fn is_clipboard(kind: Kind, raw: &[u8]) -> bool {
    if kind != Kind::Osc {
        return false;
    }
    let (number, _) = sequence::first_part(sequence::text(raw).0);
    sequence::decimal(number) == Some(52)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::tests::Chance;

    /// As on a system without ConPTY, wherever the test runs.
    fn filter() -> Filter {
        Filter {
            windows: false,
            ..Filter::new(None)
        }
    }

    /// What a filter lets through of output that comes in these parts, and what it answers.
    fn pass(filter: &mut Filter, parts: &[&[u8]]) -> (Vec<u8>, Vec<u8>) {
        let mut screen = Screen::new(80, 24, 1 << 16);
        let (mut out, mut answers) = (Vec::new(), Vec::new());
        for part in parts {
            filter.pass(part, &mut screen, &mut out, &mut answers);
        }
        // The screen has seen what the viewer sees.
        let mut viewer = Screen::new(80, 24, 1 << 16);
        viewer.feed(&out);
        assert_eq!(
            viewer.snapshot(100).escape_ascii().to_string(),
            screen.snapshot(100).escape_ascii().to_string()
        );
        (out, answers)
    }

    fn shown(bytes: &[u8]) -> String {
        bytes.escape_ascii().to_string()
    }

    /// Output in which the questions stand: they come with the cursor in row 3 and column 7.
    const FRONT: &[u8] = b"\x1b[3;5Hab";
    const BEHIND: &[u8] = b"cd\x1b[1m";

    const QUESTIONS: [(&str, &str); 77] = [
        // Where the cursor is, and whether all is well.
        ("\x1b[6n", "\x1b[3;7R"),
        ("\u{9b}6n", "\x1b[3;7R"),
        ("\x1b[?6n", "\x1b[?3;7R"),
        ("\x1b[5n", "\x1b[0n"),
        ("\x1b[9n", ""),
        ("\x1b[?15n", "\x1b[?13n"),
        ("\x1b[?25n", "\x1b[?20n"),
        ("\x1b[?26n", "\x1b[?27;1;0;0n"),
        ("\x1b[?53n", "\x1b[?50n"),
        ("\x1b[?75n", "\x1b[?70n"),
        ("\x1b[?996n", "\x1b[?997;1n"),
        ("\x1b[?63;1n", ""),
        // Who the terminal is.
        ("\x1b[c", ATTRIBUTES),
        ("\x1b[0c", ATTRIBUTES),
        ("\x1bZ", ATTRIBUTES),
        ("\u{9a}", ATTRIBUTES),
        ("\x1b[1c", ""),
        ("\x1b[>c", "\x1b[>0;2600;1c"),
        ("\x1b[>0c", "\x1b[>0;2600;1c"),
        ("\x1b[=c", "\x1bP!|00000000\x1b\\"),
        (
            "\x1b[>q",
            concat!("\x1bP>|legion ", env!("CARGO_PKG_VERSION"), "\x1b\\"),
        ),
        (
            "\x1b[>0q",
            concat!("\x1bP>|legion ", env!("CARGO_PKG_VERSION"), "\x1b\\"),
        ),
        ("\x1b[x", "\x1b[2;1;1;128;128;1;0x"),
        ("\x1b[1x", "\x1b[3;1;1;128;128;1;0x"),
        // How its modes and settings are.
        ("\x1b[?2004$p", "\x1b[?2004;2$y"),
        ("\x1b[?7$p", "\x1b[?7;1$y"),
        ("\x1b[?2026$p", "\x1b[?2026;2$y"),
        ("\x1b[?2048$p", "\x1b[?2048;0$y"),
        ("\x1b[?31234$p", "\x1b[?31234;0$y"),
        ("\x1b[4$p", "\x1b[4;2$y"),
        ("\x1b[3$p", "\x1b[3;0$y"),
        ("\x1bP$qm\x1b\\", "\x1bP1$r0m\x1b\\"),
        ("\x1bP$qr\x1b\\", "\x1bP1$r1;24r\x1b\\"),
        ("\x1bP$q q\x1b\\", "\x1bP1$r0 q\x1b\\"),
        ("\x1bP$q\"p\x1b\\", "\x1bP1$r62;1\"p\x1b\\"),
        ("\x1bP$qs\x1b\\", "\x1bP0$r\x1b\\"),
        ("\x1bP+q544e;436f\x1b\\", "\x1bP0+r544e;436f\x1b\\"),
        ("\x1bP+qno name\x1b\\", "\x1bP0+r\x1b\\"),
        ("\x1bP+Q6e\x1b\\", "\x1bP0+R6e\x1b\\"),
        ("\x1b[?u", "\x1b[?0u"),
        ("\x1b[?4m", "\x1b[>4;0m"),
        ("\x1b[?1m", ""),
        ("\x1b[?1;1;0S", "\x1b[?1;3;0S"),
        // Checksums, reports of the whole state, and where a locator is.
        ("\x1b[1;1;1;1;2;2*y", ""),
        ("\x1b[1$w", ""),
        ("\x1b[1$u", ""),
        ("\x1b[&u", ""),
        ("\x1b[\"v", ""),
        ("\x1b[1'|", ""),
        ("\x1b[#S", ""),
        // The window.
        ("\x1b[11t", "\x1b[1t"),
        ("\x1b[14t", ""),
        ("\x1b[14;2t", ""),
        ("\x1b[16t", ""),
        ("\x1b[18t", "\x1b[8;24;80t"),
        ("\x1b[19t", "\x1b[9;24;80t"),
        ("\x1b[20t", "\x1b]L\x1b\\"),
        ("\x1b[21t", "\x1b]l\x1b\\"),
        // Colours. The answer ends as the question does.
        ("\x1b]10;?\x07", "\x1b]10;rgb:e5e5/e5e5/e5e5\x07"),
        ("\x1b]11;?\x1b\\", "\x1b]11;rgb:0000/0000/0000\x1b\\"),
        ("\u{9d}11;?\u{9c}", "\x1b]11;rgb:0000/0000/0000\x1b\\"),
        (
            "\x1b]10;?;?\x07",
            "\x1b]10;rgb:e5e5/e5e5/e5e5\x07\x1b]11;rgb:0000/0000/0000\x07",
        ),
        ("\x1b]12;?\x07", "\x1b]12;rgb:e5e5/e5e5/e5e5\x07"),
        ("\x1b]17;?\x07", ""),
        ("\x1b]4;1;?\x07", "\x1b]4;1;rgb:cdcd/0000/0000\x07"),
        (
            "\x1b]4;16;?;231;?\x07",
            "\x1b]4;16;rgb:0000/0000/0000\x07\x1b]4;231;rgb:ffff/ffff/ffff\x07",
        ),
        ("\x1b]4;255;?\x07", "\x1b]4;255;rgb:eeee/eeee/eeee\x07"),
        ("\x1b]4;256;?\x07", ""),
        ("\x1b]5;0;?\x07", ""),
        ("\x1b]21;foreground=?\x1b\\", ""),
        ("\x1b]22;?__current__\x1b\\", ""),
        // The clipboard, notices, and what iTerm and Kitty tell.
        ("\x1b]52;c;?\x07", "\x1b]52;c;\x07"),
        ("\x1b]52;;?\x1b\\", "\x1b]52;;\x1b\\"),
        ("\x1b]99;i=1:p=?;\x1b\\", ""),
        ("\x1b]1337;ReportCellSize\x07", ""),
        ("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\", ""),
        // A terminal that reports its size does it in the input of the program.
        ("\x1b[?2048h", ""),
    ];

    /// What nobody answers.
    const OTHERS: [&str; 46] = [
        "text \u{4e16}\u{754c} \u{e9}",
        "\r\n\t\x08\x07",
        "\x1b[1;31m",
        "\x1b[38:2::1:2:3m",
        "\x1b[?1c",
        "\x1b[2 q",
        "\x1b[>1u",
        "\x1b[<u",
        "\x1b[=1;2u",
        "\x1b[>4;2m",
        "\x1b[u",
        "\x1b[s",
        "\x1b[2;5r",
        "\x1b[2S",
        "\x1b[2T",
        "\x1b[22;0t",
        "\x1b[23;0t",
        "\x1b[8;24;80t",
        "\x1b[?2004h",
        "\x1b[?1000;1006h",
        "\x1b[?2026h",
        "\x1b[?2026l",
        "\x1b[?1049h",
        "\x1b[?9001h",
        "\x1b[!p",
        "\x1b[1$}",
        "\x1b7",
        "\x1b8",
        "\x1b(0",
        "\x1b(B",
        "\x1b=",
        "\x1b]0;a title? of me@tower\x07",
        "\x1b]2;?\x07",
        "\x1b]7;file://tower.example/home/me\x1b\\",
        "\x1b]8;;http://nas.example/?a=?\x1b\\",
        "\x1b]8;;\x07",
        "\x1b]9;4;1;50\x07",
        "\x1b]133;A\x07",
        "\x1b]4;1;#102030\x07",
        "\x1b]104\x07",
        "\x1b]11;#102030\x1b\\",
        "\x1b]22;pointer\x1b\\",
        "\x1b]1337;SetMark\x07",
        "\x1bPq#0;2;0;0;0#0!9~-\x1b\\",
        "\x1b_Ga=T,f=24,s=1,v=1;AAAA\x1b\\",
        "\x1b^a note\x1b\\",
    ];

    #[test]
    fn a_question_is_answered_once_and_never_passes_wherever_it_is_cut() {
        for (question, answer) in QUESTIONS {
            let bytes = [FRONT, question.as_bytes(), BEHIND].concat();
            let right = (shown(&[FRONT, BEHIND].concat()), shown(answer.as_bytes()));
            for cut in 0..=bytes.len() {
                let (out, answers) = pass(&mut filter(), &[&bytes[..cut], &bytes[cut..]]);
                assert_eq!((shown(&out), shown(&answers)), right, "{question:?}, {cut}");
            }
            let single: Vec<&[u8]> = bytes.chunks(1).collect();
            let (out, answers) = pass(&mut filter(), &single);
            assert_eq!((shown(&out), shown(&answers)), right, "{question:?}");
        }
    }

    #[test]
    fn everything_else_passes_unchanged_wherever_it_is_cut() {
        // Of those that look like a question, too.
        for other in OTHERS.into_iter().chain(["\x1b(Z", "\x1b]2;a\nb\x07"]) {
            let bytes = [FRONT, other.as_bytes(), BEHIND].concat();
            for cut in 0..=bytes.len() {
                let (out, answers) = pass(&mut filter(), &[&bytes[..cut], &bytes[cut..]]);
                assert_eq!(shown(&out), shown(&bytes), "{other:?}, {cut}");
                assert_eq!(shown(&answers), "", "{other:?}");
            }
        }
    }

    #[test]
    fn questions_among_other_output_change_nothing_of_it() {
        for seed in 0..3000 {
            let mut chance = Chance::new(seed);
            let (mut bytes, mut others, mut asked) = (Vec::new(), Vec::new(), 0);
            for _ in 0..1 + chance.below(40) {
                if chance.below(3) == 0 {
                    let (question, answer) = QUESTIONS[chance.below(QUESTIONS.len())];
                    bytes.extend_from_slice(question.as_bytes());
                    asked += usize::from(!answer.is_empty());
                } else {
                    let other = OTHERS[chance.below(OTHERS.len())].as_bytes();
                    bytes.extend_from_slice(other);
                    others.extend_from_slice(other);
                }
            }
            let (out, answers) = pass(&mut filter(), &[&bytes]);
            assert_eq!(shown(&out), shown(&others), "seed {seed}");
            assert!(
                answers.iter().filter(|&&byte| byte == 0x1b).count() >= asked,
                "seed {seed}"
            );
            let mut parts = Vec::new();
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let (part, others) = rest.split_at(rest.len().min(1 + chance.below(9)));
                parts.push(part);
                rest = others;
            }
            let in_parts = pass(&mut filter(), &parts);
            assert_eq!(shown(&in_parts.0), shown(&others), "seed {seed}");
            assert_eq!(shown(&in_parts.1), shown(&answers), "seed {seed}");
        }
    }

    /// What passed holds no question any more, whatever broken sequences it is made of.
    #[test]
    fn nothing_that_passed_would_be_answered_by_the_viewer() {
        const BITS: [&str; 36] = [
            "\x1b", "[", "\x1b[", "\x1b]", "\x1bP", "\x1b_", "\x1b^", "\\", "\x1b\\", "\x07",
            "\x18", "\x1a", "6", "n", "c", "?", ";", "4;1;", "10;", "52;c;", "$q", "+q", "m", "$",
            "p", "u", ">", "q", "Ga=q", ",", ":", "\n", "\u{9b}", "\u{9d}", "\u{9c}", "a",
        ];
        for seed in 0..10_000 {
            let mut chance = Chance::new(seed + 1_000_000);
            let mut bytes = Vec::new();
            for _ in 0..1 + chance.below(40) {
                match chance.below(12) {
                    0 => bytes.extend_from_slice(QUESTIONS[chance.below(77)].0.as_bytes()),
                    1 => bytes.extend_from_slice(OTHERS[chance.below(46)].as_bytes()),
                    2 => bytes.push(chance.below(256) as u8),
                    // What control characters can be made of.
                    3 => bytes.push(b"\xc2\x9b\x9d\xe2\x80\x05"[chance.below(6)]),
                    _ => bytes.extend_from_slice(BITS[chance.below(36)].as_bytes()),
                }
            }
            // So that nothing is left open.
            bytes.extend_from_slice(b"\x18.");
            let (out, _) = pass(&mut filter(), &[&bytes]);
            let (again, answers) = pass(&mut filter(), &[&out]);
            let what = format!("seed {seed}: {}", bytes.escape_ascii());
            assert_eq!(shown(&answers), "", "{what}");
            assert_eq!(shown(&again), shown(&out), "{what}");
            let parts: Vec<&[u8]> = bytes.chunks(1 + chance.below(3)).collect();
            assert_eq!(shown(&pass(&mut filter(), &parts).0), shown(&out), "{what}");
        }
    }

    #[test]
    fn an_answer_is_what_the_program_has_set() {
        let ask = |bytes: &str| shown(&pass(&mut filter(), &[bytes.as_bytes()]).1);
        for (bytes, answer) in [
            ("\x1b[?2004h\x1b[?2004$p", "\x1b[?2004;1$y"),
            ("\x1b[?1049h\x1b[?1049$p", "\x1b[?1049;1$y"),
            ("\x1b[?25l\x1b[?25$p", "\x1b[?25;2$y"),
            ("\x1b[4h\x1b[4$p", "\x1b[4;1$y"),
            ("\x1b[>5u\x1b[?u", "\x1b[?5u"),
            ("\x1b[>4;2m\x1b[?4m", "\x1b[>4;2m"),
            ("\x1b[5 q\x1bP$q q\x1b\\", "\x1bP1$r5 q\x1b\\"),
            ("\x1b[3;9r\x1bP$qr\x1b\\", "\x1bP1$r3;9r\x1b\\"),
            ("\x1b[1;4;31m\x1bP$qm\x1b\\", "\x1bP1$r0;1;4;31m\x1b\\"),
            (
                "\x1b]4;7;#102030\x07\x1b]4;7;?\x07",
                "\x1b]4;7;rgb:1010/2020/3030\x07",
            ),
            (
                "\x1b]11;#f0f0f0\x07\x1b]11;?\x07\x1b[?996n",
                "\x1b]11;rgb:f0f0/f0f0/f0f0\x07\x1b[?997;2n",
            ),
            // Counted from the margin, as the program does it.
            ("\x1b[3;9r\x1b[?6h\x1b[2;4H\x1b[6n", "\x1b[2;4R"),
            // A control character inside a question counts before it.
            ("ab\x1b[\r6n", "\x1b[1;1R"),
        ] {
            assert_eq!(ask(bytes), shown(answer.as_bytes()), "{bytes:?}");
        }
    }

    #[test]
    fn colours_are_those_of_the_viewer() {
        let mut filter = Filter {
            windows: false,
            ..Filter::new(Some(Colors {
                fg: [1, 2, 3],
                bg: [250, 251, 252],
            }))
        };
        let question = b"\x1b]10;?\x07\x1b]11;?\x07\x1b[?996n";
        assert_eq!(
            shown(&pass(&mut filter, &[question]).1),
            shown(b"\x1b]10;rgb:0101/0202/0303\x07\x1b]11;rgb:fafa/fbfb/fcfc\x07\x1b[?997;2n")
        );
        filter.set_colors(None);
        assert_eq!(filter.colors(), None);
        assert_eq!(
            shown(&pass(&mut filter, &[b"\x1b]11;?\x07"]).1),
            shown(b"\x1b]11;rgb:0000/0000/0000\x07")
        );
    }

    #[test]
    fn what_stands_beside_a_question_in_one_sequence_is_kept() {
        for (bytes, kept) in [
            ("\x1b]4;1;#111;2;?;3;#333\x07", "\x1b]4;1;#111;3;#333\x07"),
            ("\x1b]10;#111;?\x1b\\", "\x1b]10;#111\x1b\\"),
            ("\x1b]10;?;#222\x1b\\", "\x1b]11;#222\x1b\\"),
            ("\x1b[?2048;2004h", "\x1b[?2004h"),
            ("\x1b[?25;2048;7l", "\x1b[?25;7l"),
            ("\x1b[\n6n", "\n"),
            ("\x1b\t[6\rn", "\t\r"),
            ("\x1b\u{e9}Z", ""),
            ("\x1b]\n11;?\x07", ""),
            ("\x1b\r]1\x011;?\x07", "\r"),
            ("\x1b\x7fP\n+q6e\x1b\\", ""),
            ("\x1b\x07_\nGa=q;\x1b\\", "\x07"),
            // This one means a question by itself.
            ("a\x05b", "a\0b"),
            ("\x1b[1\x05;2m", "\x1b[1\0;2m"),
            ("\x1b\x05]2;a\x07", "\x1b\0]2;a\x07"),
            ("\x1b[1\x05\x18m", "\x1b[1\0\x18m"),
            ("\x1b]2;a\x05b\x07", "\x1b]2;a\0b\x07"),
        ] {
            let (out, _) = pass(&mut filter(), &[bytes.as_bytes()]);
            assert_eq!(shown(&out), shown(kept.as_bytes()), "{bytes:?}");
        }
    }

    /// The question ended the sequence in front of it. Without it, the next text would go on with
    /// that sequence.
    #[test]
    fn a_sequence_that_a_question_broke_off_stays_broken_off() {
        for (broken, question) in [
            ("\x1b[3", "\x1b[6n"),
            ("\x1b]2;half a title", "\x1b[c"),
            ("\x1bPq~~", "\x1b]11;?\x07"),
            ("\x1b", "\x1b[5n"),
        ] {
            let bytes = [broken, question, "1m\x07text"].concat();
            for cut in 0..=bytes.len() {
                let bytes = bytes.as_bytes();
                let (out, answers) = pass(&mut filter(), &[&bytes[..cut], &bytes[cut..]]);
                assert_eq!(
                    shown(&out),
                    shown([broken, "\x181m\x07text"].concat().as_bytes())
                );
                assert!(!answers.is_empty());
                let mut screen = Screen::new(20, 2, 0);
                screen.feed(&out);
                assert_eq!(screen.text(0), "1mtext");
            }
        }
    }

    #[test]
    fn what_stands_around_a_question_makes_no_new_one() {
        for bytes in [
            &b"\xc2\x1b[5n\x9b6n"[..],
            b"\xc2\x05\x9b6n",
            b"\x1b[8\xc2\x05\x9b14t",
            b"\x1b]2;\xc2\x05\x9b6n\x07",
            b"\x1b[6\x1b[5n\xc2\x9bn",
        ] {
            let (out, answers) = pass(&mut filter(), &[bytes]);
            let (again, more) = pass(&mut filter(), &[&out]);
            assert_eq!(shown(&again), shown(&out));
            assert_eq!(shown(&more), "", "{} {}", shown(bytes), shown(&answers));
        }
    }

    /// Some terminals answer a text that something else broke off.
    #[test]
    fn a_question_that_is_broken_off_does_not_pass_either() {
        let long = "1;#111;".repeat(2000);
        for broken in [
            "\x1b]11;?",
            "\x1b]1\n1;?",
            "\x1b]4;1;?",
            &format!("\x1b]4;{long}1;?"),
            "\x1b]52;c;?",
            "\x1b]52;c;aGk=",
            &format!("\x1b]52;c;{}", "QUJD".repeat(4000)),
            "\x1bP$qm",
            "\x1bP+q6e",
            "\x1b_Ga=q",
        ] {
            for (end, left) in [
                ("\x18m", "m"),
                ("\x1am", "m"),
                ("\x1b[1m", "\x1b[1m"),
                ("\x1b[6n", ""),
                ("\u{9b}1m", "\u{9b}1m"),
            ] {
                let mut filter = filter();
                let bytes = ["a", broken, end, "b"].concat();
                let (out, _) = pass(&mut filter, &[bytes.as_bytes()]);
                assert_eq!(shown(&out), shown(["a", left, "b"].concat().as_bytes()));
                assert!(filter.clipboard().is_empty());
            }
            // Nor does it leave the sequence before it open.
            let bytes = ["\x1b[3", broken, "\x18", "1m"].concat();
            let (out, _) = pass(&mut filter(), &[bytes.as_bytes()]);
            assert_eq!(shown(&out), shown(b"\x1b[3\x181m"));
        }
    }

    /// Terminals pass over such characters without counting them.
    #[test]
    fn no_question_hides_behind_what_terminals_pass_over() {
        let junk = "\x01".repeat(20_000);
        for question in [
            format!("\x1b]{junk}11;?\x07"),
            format!("\x1b]11;{junk}?\x07"),
            format!("\x1b]{}11;?\x07", "0".repeat(20_000)),
            format!("\x1b[{junk}6n"),
            format!("\x1b{junk}[6n"),
            format!("\x1bP{junk}+q6e\x1b\\"),
            format!("\x1b_G{}a=q;\x1b\\", "i=1,".repeat(5000)),
        ] {
            for length in [100, 8192, 1 << 20] {
                let bytes = ["a", &question, "b"].concat();
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, _) = pass(&mut filter(), &parts);
                assert_eq!(shown(&out).replace("\\x01", ""), "ab");
            }
        }
    }

    #[test]
    fn windows_does_not_get_its_mode_for_keys_through() {
        let mut windows = Filter {
            windows: true,
            ..Filter::new(None)
        };
        let mut ssh = Filter {
            windows: true,
            ..Filter::for_ssh()
        };
        for filter in [&mut windows, &mut ssh] {
            for (bytes, kept) in [
                ("a\x1b[?9001hb", "ab"),
                ("a\x1b[?9001lb", "ab"),
                ("a\x1b[?9001;1004hb", "a\x1b[?1004hb"),
                ("a\x1b[?1004;9001lb", "a\x1b[?1004lb"),
                ("a\x1b[9001hb", "a\x1b[9001hb"),
            ] {
                let bytes = bytes.as_bytes();
                for cut in 0..=bytes.len() {
                    let (out, answers) = pass(filter, &[&bytes[..cut], &bytes[cut..]]);
                    assert_eq!(shown(&out), shown(kept.as_bytes()));
                    assert!(answers.is_empty());
                }
            }
        }
        assert_eq!(Filter::new(None).windows, cfg!(windows));
        assert_eq!(Filter::for_ssh().windows, cfg!(windows));
    }

    /// The terminal of an ssh client answers by itself.
    #[test]
    fn an_ssh_client_gets_the_questions() {
        for windows in [false, true] {
            let all: Vec<u8> = QUESTIONS
                .iter()
                .map(|(question, _)| *question)
                .chain(OTHERS.into_iter().filter(|other| !other.contains("9001")))
                .chain(["\x1b]52;c;aGk=\x07", "\x1b]2;half"])
                .collect::<String>()
                .into_bytes();
            for length in [1, 7, all.len()] {
                let mut filter = Filter {
                    windows,
                    ..Filter::for_ssh()
                };
                let mut screen = Screen::new(80, 24, 0);
                let (mut out, mut answers) = (Vec::new(), Vec::new());
                for part in all.chunks(length) {
                    filter.pass(part, &mut screen, &mut out, &mut answers);
                }
                filter.finish(&mut screen, &mut out);
                assert_eq!(shown(&out), shown(&all));
                assert!(answers.is_empty() && filter.clipboard().is_empty());
            }
        }
    }

    #[test]
    fn a_text_for_the_clipboard_can_be_found_in_the_output() {
        let long = format!("\x1b]52;c;{}\x1b\\", "QUJD".repeat(20_000));
        for write in ["\x1b]52;c;aGVsbG8=\x07", "\u{9d}52;p;aGk=\u{9c}", &long] {
            let bytes = format!("ab{write}cd{write}\x1b]2;t\x07");
            let cuts: Vec<usize> = match bytes.len() {
                length if length > 1000 => vec![1, 4, 9, 8191, 8192, 8193, 20_000, length],
                length => (1..=length).collect(),
            };
            for length in cuts {
                let mut filter = filter();
                let mut screen = Screen::new(80, 24, 0);
                let (mut all, mut answers, mut found) = (Vec::new(), Vec::new(), 0);
                for part in bytes.as_bytes().chunks(length) {
                    let mut out = b"old".to_vec();
                    filter.pass(part, &mut screen, &mut out, &mut answers);
                    for range in filter.clipboard() {
                        assert_eq!(&out[range.clone()], write.as_bytes());
                        found += 1;
                    }
                    all.extend_from_slice(&out[3..]);
                }
                assert_eq!((all == bytes.as_bytes(), found), (true, 2), "{length}");
                assert!(answers.is_empty());
            }
        }
    }

    /// It is taken out for viewers that may not type.
    #[test]
    fn what_is_around_a_text_for_the_clipboard_does_not_join_without_it() {
        let mut filter = filter();
        let bytes = b"\x1b]11\x1b]52;c;aGk=\x07;?\x07";
        let (out, _) = pass(&mut filter, &[bytes]);
        let [range] = filter.clipboard() else {
            panic!("there is one");
        };
        assert_eq!(shown(&out[range.clone()]), shown(b"\x1b]52;c;aGk=\x07"));
        let others = [&out[..range.start], &out[range.end..]].concat();
        assert_eq!(shown(&others), shown(b"\x1b]11\x18;?\x07"));
    }

    #[test]
    fn a_clipboard_takes_100_kib_and_no_more() {
        let write = |length: usize| {
            let start = "\x1b]52;c;";
            format!("{start}{}\x07", "A".repeat(length - start.len() - 1))
        };
        let (most, more) = (write(CLIPBOARD), write(CLIPBOARD + 1));
        for length in [1000, 200_000] {
            let bytes = ["a", &most, "b", &more, "c"].concat();
            let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
            let (out, answers) = pass(&mut filter(), &parts);
            assert!(out == ["a", &most, "bc"].concat().as_bytes());
            assert!(answers.is_empty());
        }
    }

    #[test]
    fn long_images_pass_and_long_questions_do_not() {
        for (start, end) in [
            ("\x1bPq", "\x1b\\"),
            ("\x1bP0;1;0q", "\x1b\\"),
            ("\x1b]1337;File=inline=1:", "\x07"),
            ("\x1b_Gf=24,a=T;", "\x1b\\"),
            ("\x1b]8;;http://tower.example/", "\x07"),
        ] {
            let bytes = format!("a{start}{}{end}b", "A?;".repeat(50_000));
            for length in [7, 8191, 8192, 8193, 1 << 20] {
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, answers) = pass(&mut filter(), &parts);
                assert!(out == bytes.as_bytes(), "{start:?} {length}");
                assert!(answers.is_empty());
            }
        }
        for (start, end) in [
            ("\x1b]4;1;?;", "\x07"),
            ("\x1b]11;?;", "\x07"),
            ("\x1b]52;c;?", "\x07"),
            ("\x1bP+q", "\x1b\\"),
            ("\x1b_Ga=q,f=24;", "\x1b\\"),
            ("\x1b[?6;", "n"),
        ] {
            let bytes = format!("a{start}{}{end}b", "1;1;".repeat(5_000));
            for length in [7, 8191, 8192, 8193, 1 << 20] {
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, _) = pass(&mut filter(), &parts);
                assert_eq!(shown(&out), "ab", "{start:?} {length}");
            }
        }
    }

    #[test]
    fn a_program_that_only_asks_fills_no_memory() {
        let mut screen = Screen::new(80, 24, 0);
        let (mut out, mut answers) = (Vec::new(), Vec::new());
        let questions = b"\x1b[c\x1b]4;1;?\x07".repeat(10_000);
        let mut filter = filter();
        filter.pass(&questions, &mut screen, &mut out, &mut answers);
        assert!(out.is_empty());
        assert!(answers.len() <= WAITING && answers.len() > WAITING - 100);
        // Each of them whole. And as soon as the program reads, it gets new ones.
        assert!(answers.ends_with(b"c") || answers.ends_with(b"\x07"));
        answers.clear();
        filter.pass(b"\x1b[5n", &mut screen, &mut out, &mut answers);
        assert_eq!(shown(&answers), shown(b"\x1b[0n"));
    }

    #[test]
    fn half_a_sequence_at_the_end_goes_nowhere() {
        let mut filter = filter();
        let mut screen = Screen::new(80, 24, 0);
        let (mut out, mut answers) = (Vec::new(), Vec::new());
        filter.pass(b"a\x1b]52;c;aa", &mut screen, &mut out, &mut answers);
        filter.finish(&mut screen, &mut out);
        assert_eq!(shown(&out), "a");
        assert_eq!(
            format!("{filter:?}"),
            "Filter { colors: None, answers: true, .. }"
        );
    }
}
