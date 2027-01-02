//! Questions of a program to its terminal, such as where the cursor stands. The holder answers them
//! itself, so that each is answered once, however many look.
//!
//! Terminals give many such answers. Every question that is known to get one from some terminal is
//! taken out here. If there is no good answer, the program gets none, as from a terminal that does
//! not know the question. Where one terminal or another knows more questions of a kind than could be
//! listed, the harmless ones are listed instead, and only they pass.
//!
//! Everything else passes as it came, but for a few things that some terminal would answer after
//! all. An image of Kitty is told to be quiet, and a notice not to tell when it is closed. What is
//! broken off is left out, and so are the few sequences against the rules that some terminal could
//! take for a question.
//!
//! Terminals read what is against the rules in different ways: some count ten digits and some five,
//! some pass over a character that another one stops at. Here a text counts as the worst that any of
//! them makes of it. None that a program sends in earnest is open to doubt.
//!
//! Above all they do not agree about bytes from 0x80 on. Some take one of 0x80 to 0x9F for a control
//! character, in places even where it is the inside of a letter. So what is no text becomes the sign
//! for that (U+FFFD), and in sequences other characters than those of ASCII stand only where a title
//! or the like may have them.
//!
//! What a viewer's terminal sends because its user does something is not meant here: keys, the
//! mouse, pasted text, and the focus.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use legion_wire::hold::Colors;

use crate::screen::Screen;
use crate::screen::scan::{Kind, Piece, Scan};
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
/// Modes in which every viewer's terminal would send something by itself: whether it can be seen and
/// its size, both at once, and questions about the clipboard instead of pasted text.
const REPORTS: [u16; 3] = [2033, 2048, 5522];

/// A single control character that asks for a name that somebody once wrote into the terminal.
const CALL: u8 = 0x05;
/// Those that end a sequence without any effect.
const CANCELS: [u8; 2] = [0x18, 0x1a];
/// What ends a text for every terminal, and is nothing anywhere else.
const CLOSE: &[u8] = b"\x1b\\";

/// Takes the questions out of the output of a program.
pub struct Filter {
    colors: Option<Colors>,
    /// Questions are answered here. If not, whoever looks does it.
    answers: bool,
    /// The program runs behind ConPTY.
    windows: bool,
    scan: Scan,
    /// What becomes of the long sequence that we are in.
    long: Option<Long>,
    /// It began with `ESC`, and not with the one character that means the same.
    escaped: bool,
    /// A text for the clipboard whose end has not come.
    held: Vec<u8>,
    /// What passed last was the start of a sequence that the program broke off. Only an ssh client
    /// gets such.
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

/// What a text is to the terminal that makes the worst of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sense {
    /// None answers it.
    Plain,
    /// It goes to the clipboard.
    Clipboard,
    /// Some terminal answers it, or takes something else for it.
    Asks,
    /// It is not whole, and what comes next could make any of these of it.
    Open,
}

/// What becomes of a whole sequence without a text.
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
            long: None,
            escaped: false,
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
    ///
    /// A long one of which the most has passed is ended, or else a viewer's terminal would take all
    /// that comes later for more of it.
    pub fn finish(&mut self, screen: &mut Screen, out: &mut Vec<u8>) {
        self.clipboard.clear();
        let mut rest = self.scan.finish();
        if self.answers {
            rest.clear();
            if self.long == Some(Long::Pass) {
                rest.extend_from_slice(CLOSE);
            }
        }
        self.forget();
        screen.feed(&rest);
        out.extend_from_slice(&rest);
    }

    /// Where in `out` the last call of [`Filter::pass`] has put texts for the clipboard. Only who
    /// may type into the terminal should get them.
    ///
    /// This is `ESC ] 52`, and the one form of `ESC ] 1337 ; Copy=` that holds all of the text.
    /// Other ways to the clipboard come in parts that nobody could count, or are answered. They are
    /// taken out.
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
            Piece::Plain(text) => self.print(text, out),
            Piece::Whole(kind, raw) => self.whole(kind, raw, screen, out, answers),
            Piece::Broken(_, raw) if !self.answers => {
                out.extend_from_slice(raw);
                self.broken = is_open(raw);
                self.forget();
            }
            Piece::Broken(Some(kind), raw) => self.broken_off(kind, raw, screen, out),
            Piece::Broken(None, raw) => {
                if self.long == Some(Long::Pass) {
                    self.emit(&ascii(raw), out);
                    // What has passed of it ends here for every terminal.
                    out.extend_from_slice(CLOSE);
                }
                self.forget();
            }
            Piece::Begin(kind, raw) => {
                let fate = self.long_fate(kind, raw);
                self.long = Some(fate);
                self.escaped = raw.first() == Some(&0x1b);
                if fate == Long::Pass && self.answers {
                    self.emit(&hushed(kind, raw, false), out);
                } else {
                    self.more(raw, out);
                }
                self.broken = false;
            }
            Piece::More(raw) => self.more(raw, out),
            Piece::End(raw) => {
                let (rest, end) = match raw.strip_suffix(END) {
                    Some(rest) if self.answers && self.escaped => (rest, CLOSE),
                    Some(rest) => (rest, END),
                    None => (raw, &b""[..]),
                };
                self.more(rest, out);
                match self.long {
                    Some(Long::Hold) => {
                        self.more(end, out);
                        let whole = std::mem::take(&mut self.held);
                        self.whole(Kind::Osc, &whole, screen, out, answers);
                    }
                    Some(Long::Pass) => out.extend_from_slice(end),
                    _ => {}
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
        if let Some((controls, sequence)) = tidy(kind, raw)
            && (self.answers || self.fate(kind, &sequence, screen, &mut Vec::new()) != Fate::Pass)
        {
            // They work before the sequence does, so an answer may depend on them.
            self.obey(&controls, screen, out);
            self.whole(kind, &sequence, screen, out, answers);
            return;
        }
        if self.answers && is_text(kind) {
            self.text(kind, raw, screen, out, answers);
            return;
        }
        match self.fate(kind, raw, screen, answers) {
            Fate::Pass => out.extend_from_slice(raw),
            Fate::Replace(rest) => {
                if rest.is_empty() {
                    self.end_broken(out);
                }
                out.extend_from_slice(&rest);
            }
        }
        self.broken = false;
    }

    /// A whole sequence with a text.
    fn text(
        &mut self,
        kind: Kind,
        raw: &[u8],
        screen: &Screen,
        out: &mut Vec<u8>,
        answers: &mut Vec<u8>,
    ) {
        match sense(kind, raw, true) {
            Sense::Plain | Sense::Open => self.emit(&hushed(kind, raw, true), out),
            Sense::Clipboard => {
                let start = out.len();
                self.emit(&hushed(kind, raw, true), out);
                self.clipboard.push(start..out.len());
            }
            Sense::Asks => out.extend_from_slice(&self.reply(kind, raw, screen, answers)),
        }
    }

    /// The start of a sequence that something else broke off. Most terminals forget it. But some
    /// take a text for whole then, some do not see the end and go on with what comes next, and some
    /// are still behind `ESC [` after they have cancelled it. So nothing of it passes but the
    /// control characters in it, which worked before.
    fn broken_off(&mut self, kind: Kind, raw: &[u8], screen: &mut Screen, out: &mut Vec<u8>) {
        let (controls, _) = sequence::apart(kind, raw).unwrap_or_default();
        self.obey(&controls, screen, out);
    }

    /// Passes on the control characters that stood in a sequence, in front of what is left of it.
    fn obey(&mut self, controls: &[u8], screen: &mut Screen, out: &mut Vec<u8>) {
        self.end_broken(out);
        let all = controls.iter().copied();
        out.extend(all.filter(|&byte| byte != CALL && !CANCELS.contains(&byte)));
        screen.feed(&out[self.fed..]);
        self.fed = out.len();
    }

    /// A sequence that is taken out would have ended the broken one before it. This does it too, or
    /// else the text behind it would go on with that one.
    fn end_broken(&mut self, out: &mut Vec<u8>) {
        if std::mem::take(&mut self.broken) {
            out.push(CANCELS[0]);
        }
    }

    /// Passes text on. A terminal that decodes it before it looks for sequences shows the sign for
    /// what is no text, and others would take some of it for control characters.
    ///
    /// A call becomes a zero, which terminals ignore wherever it stands. So does a cancel, which
    /// means nothing outside of a sequence, but begins what `rz` sends to ask for a file. Some
    /// terminals answer that, if only by cancelling it.
    fn print(&self, text: &[u8], out: &mut Vec<u8>) {
        if !self.answers {
            out.extend_from_slice(text);
            return;
        }
        let start = out.len();
        out.extend_from_slice(&characters(text));
        let asks = |byte: u8| byte == CALL || byte == CANCELS[0];
        // Without a way out in the middle, this is a few instructions for many bytes.
        if text.iter().fold(false, |any, &byte| any | asks(byte)) {
            let calls = out[start..].iter_mut().filter(|byte| asks(**byte));
            calls.for_each(|byte| *byte = 0);
        }
    }

    /// Passes on what belongs to a sequence with a text. A call in it becomes a zero as well.
    fn emit(&self, bytes: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(bytes);
        if bytes.contains(&CALL) {
            let calls = out[start..].iter_mut().filter(|byte| **byte == CALL);
            calls.for_each(|byte| *byte = 0);
        }
    }

    fn more(&mut self, raw: &[u8], out: &mut Vec<u8>) {
        match self.long {
            Some(Long::Pass) if self.answers => self.emit(&ascii(raw), out),
            Some(Long::Pass) => out.extend_from_slice(raw),
            Some(Long::Hold) if self.held.len() + raw.len() <= CLIPBOARD => {
                self.held.extend_from_slice(raw);
            }
            _ => {
                self.held = Vec::new();
                self.long = Some(Long::Drop);
            }
        }
    }

    /// The long sequence is over.
    fn forget(&mut self) {
        self.long = None;
        self.held = Vec::new();
    }

    /// Images are long, and texts for the clipboard. A question is not. What might be one and is
    /// longer than we can look at passes nowhere.
    fn long_fate(&self, kind: Kind, raw: &[u8]) -> Long {
        if !self.answers {
            return Long::Pass;
        }
        if !is_text(kind) || tidy(kind, raw).is_some() {
            return Long::Drop;
        }
        match sense(kind, raw, false) {
            Sense::Plain => Long::Pass,
            Sense::Clipboard => Long::Hold,
            Sense::Asks | Sense::Open => Long::Drop,
        }
    }

    fn fate(&self, kind: Kind, raw: &[u8], screen: &Screen, answers: &mut Vec<u8>) -> Fate {
        if self.answers && kind == Kind::Escape {
            return match raw {
                [0x1b, b'Z'] | [0xc2, 0x9a] => {
                    put(ATTRIBUTES, answers);
                    TAKEN
                }
                // Behind any other than `ESC % G`, some terminals read byte by byte, and find
                // control characters inside of letters.
                [0x1b, b'%', set @ ..] if set != b"G" => TAKEN,
                _ => Fate::Pass,
            };
        }
        if kind != Kind::Csi || !may_matter(raw) {
            return Fate::Pass;
        }
        let csi = Csi::read(raw);
        if matches!(csi.last, b'h' | b'l') {
            return self.modes(raw, &csi);
        }
        // Nobody is asked by a sequence that is wrong, or that there is not. Some terminal may still
        // think so, which passes over a part of it.
        let is_right = csi.sound && csi.between[1] == 0;
        if is_right
            && self.answers
            && let Some(answer) = csi_answer(&csi, self, screen)
        {
            put(&answer, answers);
            return TAKEN;
        }
        if self.answers && !(is_right && is_harmless(raw, &csi)) {
            return TAKEN;
        }
        Fate::Pass
    }

    /// Takes out the modes that must not reach a viewer.
    fn modes(&self, raw: &[u8], csi: &Csi) -> Fate {
        let usual = (csi.mark, csi.between[0]) == (b'?', 0);
        let out = |mode: u16| {
            let reports = |one: &u16| {
                // Kitty counts the modes without `?` with the others, and looks at no other mark.
                mode == *one || u32::from(mode) == u32::from(*one) << 5
            };
            (self.windows && usual && mode == WIN32_INPUT)
                || (self.answers && REPORTS.iter().any(reports))
        };
        if self.answers && csi.odd {
            return TAKEN;
        }
        if !csi.all().iter().any(|&mode| out(mode)) {
            return Fate::Pass;
        }
        let kept: Vec<String> = csi
            .all()
            .iter()
            .filter(|mode| !out(**mode))
            .map(u16::to_string)
            .collect();
        // One that is wrong has no effect, so nothing of it has to be kept.
        if kept.is_empty() || !csi.sound || !usual || csi.all().len() > csi.len() {
            return TAKEN;
        }
        let mut rest = raw[..INTRODUCER].to_vec();
        rest.extend_from_slice(format!("?{}{}", kept.join(";"), char::from(csi.last)).as_bytes());
        Fate::Replace(rest)
    }

    /// Answers a text in which there is a question, as far as there is an answer, and says what has
    /// to pass all the same.
    fn reply(&self, kind: Kind, raw: &[u8], screen: &Screen, answers: &mut Vec<u8>) -> Vec<u8> {
        let (head, body, end) = sequence::parts(kind, raw, true);
        let text = plain(body);
        match kind {
            Kind::Osc => self.osc(&text, (head, end_for(raw, end)), screen, answers),
            Kind::Dcs => {
                match request(&text) {
                    Some((b"$q", what)) => put(&setting(what, screen), answers),
                    Some((kind @ (b"+q" | b"+Q"), names)) => {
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
                    }
                    _ => {}
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn osc(
        &self,
        text: &[u8],
        (head, end): (&[u8], &[u8]),
        screen: &Screen,
        answers: &mut Vec<u8>,
    ) -> Vec<u8> {
        let (number, rest) = sequence::first_part(text);
        let (Some(number), Some(rest)) = (sequence::decimal(number), rest) else {
            return Vec::new();
        };
        let mut kept = Vec::new();
        if !rest.contains(&b'?') {
            return kept;
        }
        // The answer ends as the question does.
        let close = if end == b"\x07" { "\x07" } else { "\x1b\\" };
        let mut keep = |text: &[u8]| {
            for part in [head, text, end] {
                kept.extend_from_slice(part);
            }
        };
        let parts = rest.split(|&byte| byte == b';');
        match number {
            4 | 5 => {
                let parts: Vec<&[u8]> = parts.collect();
                let mut others = Vec::new();
                for pair in parts.chunks(2) {
                    let [index, color] = pair else { continue };
                    let Some(index) = sequence::decimal(index).filter(|index| *index < 256) else {
                        continue;
                    };
                    if !color.contains(&b'?') {
                        others.push(pair.join(&b';'));
                    } else if number == 4 && *color == b"?" {
                        let color = text_of(self.palette(index as u16, screen));
                        put(&format!("\x1b]4;{index};{color}{close}"), answers);
                    }
                }
                if !others.is_empty() {
                    keep(&[format!("{number};").as_bytes(), &others.join(&b';')].concat());
                }
            }
            // The second colour is the one of the next number, and so on.
            10..=19 => {
                for (number, part) in (number..=19).zip(parts) {
                    if part == b"?" {
                        if let Some(color) = self.color(number as u16, screen) {
                            put(&format!("\x1b]{number};{}{close}", text_of(color)), answers);
                        }
                    } else if !part.is_empty() && !part.contains(&b'?') {
                        keep(&[format!("{number};").as_bytes(), part].concat());
                    }
                }
            }
            // What is on a viewer's clipboard is none of the program's business. An empty answer
            // says so at once; without one it would wait.
            52 if has_question(rest) => {
                let which: String = sequence::first_part(rest)
                    .0
                    .iter()
                    .filter(|byte| b"cpqs01234567".contains(byte))
                    .take(12)
                    .map(|&byte| char::from(byte))
                    .collect();
                put(&format!("\x1b]52;{which};{close}"), answers);
            }
            _ => {}
        }
        kept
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
/// cursor, which their last character shows, if there is nothing but numbers before it.
fn may_matter(raw: &[u8]) -> bool {
    let Some((last, rest)) = raw.split_last() else {
        return false;
    };
    let numbers = rest.get(INTRODUCER..).unwrap_or_default();
    !b"@ABCDEFGHJKLMPXadefgmr`".contains(last)
        || !numbers.iter().all(|byte| matches!(byte, b'0'..=b';'))
}

/// The answer to a sequence `ESC [`, or `None` if it gets none.
fn csi_answer(csi: &Csi, filter: &Filter, screen: &Screen) -> Option<String> {
    let number = csi.number(0);
    let (row, column) = screen.counted_cursor();
    let (cols, rows) = screen.size();
    Some(match (csi.mark, csi.between[0], csi.last) {
        (0, 0, b'n') => match number {
            5 => "\x1b[0n".to_string(),
            6 => format!("\x1b[{row};{column}R"),
            _ => return None,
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
            _ => return None,
        },
        (0, 0, b'c') if number == 0 => ATTRIBUTES.to_string(),
        // What `alacritty` says of itself. Programs know it, and expect of it about what the screen
        // here can do.
        (b'>', 0, b'c') if number == 0 => "\x1b[>0;2600;1c".to_string(),
        (b'=', 0, b'c') if number == 0 => "\x1bP!|00000000\x1b\\".to_string(),
        (b'>', 0, b'q') if number == 0 => {
            format!("\x1bP>|legion {}\x1b\\", env!("CARGO_PKG_VERSION"))
        }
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
        (0, 0, b't') => match number {
            11 => "\x1b[1t".to_string(),
            18 => format!("\x1b[8;{rows};{cols}t"),
            19 => format!("\x1b[9;{rows};{cols}t"),
            // Never the title: a program can write one that reads like a command.
            20 => "\x1b]L\x1b\\".to_string(),
            21 => "\x1b]l\x1b\\".to_string(),
            // Sizes in pixels differ from viewer to viewer.
            _ => return None,
        },
        (0, 0, b'x') if number < 2 => format!("\x1b[{};1;1;128;128;1;0x", number + 2),
        // No images for programs that ask first.
        (b'?', 0, b'S') => format!("\x1b[?{number};3;0S"),
        _ => return None,
    })
}

/// Whether a sequence `ESC [` passes that gets no answer here.
///
/// There are last characters with which some terminal asks for something: with one mark or another
/// in front of the numbers, and one character or another behind them. Terminals that look at less of
/// it take even more for a question. So with these only what is listed here passes, which is what
/// programs use and nobody answers.
fn is_harmless(raw: &[u8], csi: &Csi) -> bool {
    let number = csi.number(0);
    // Another terminal may read other numbers.
    let unsure = csi.odd || csi.all().len() > csi.len();
    match (csi.last, csi.mark, csi.between[0]) {
        // The cursor of the Linux console.
        (b'c', b'?', 0) => number != 0 && !unsure,
        // No longer writes some keys in another way.
        (b'n', b'>', 0) => !csi.odd && !matches!(number, 5 | 6),
        (b'g' | b'S', 0, 0) | (b'm', 0 | b'>', 0) => true,
        (b'p', 0, b'!' | b'"' | b'#') | (b'p', b'>', 0) => true,
        // Not the cursors that Kitty shows beside its own. Nobody is told here that there are such,
        // and another terminal takes them for the question which one it is.
        (b'q', 0, 0 | b' ' | b'"' | b'#') => true,
        // The window.
        (b't', 0, 0) => !unsure && matches!(number, 0..=10 | 22..),
        (b't', 0, b' ' | b'$') => !unsure && !matches!(number, 11 | 13..=16 | 18..=21),
        // How titles are written.
        (b't', b'>', 0) => !unsure && csi.all().iter().all(|&number| number < 4),
        // The saved cursor. Behind a number, xterm passes over this and is still in the sequence.
        (b'u', 0, 0) => raw.len() == INTRODUCER + 1,
        (b'u', b'<' | b'=' | b'>', 0) => true,
        // Parts of the screen.
        (b'v', 0, b'$') | (b'z', 0, b'$' | b'\'') | (b'|', 0, b'$' | b'*') => true,
        (b'x', 0, b'$' | b'*') => !unsure && number > 1,
        (b'c' | b'g' | b'm' | b'n' | b'p' | b'q' | b'R' | b'S' | b't'..=b'z' | b'|', ..) => false,
        _ => true,
    }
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

/// The end of a text as one character, which not every terminal knows.
const END: &[u8] = b"\xc2\x9c";

fn is_text(kind: Kind) -> bool {
    !matches!(kind, Kind::Escape | Kind::Csi)
}

/// What a terminal reads that passes over everything but plain characters. There are such, for
/// control characters and for what is no text, and one that stops there reads no more than this.
fn plain(body: &[u8]) -> Cow<'_, [u8]> {
    let is_plain = |byte: &u8| (b' '..0x7f).contains(byte);
    if body.iter().all(is_plain) {
        return Cow::Borrowed(body);
    }
    Cow::Owned(body.iter().copied().filter(|byte| is_plain(byte)).collect())
}

/// The same without the control characters of the second set, and all else that is no ASCII. There
/// are terminals that look for them in every byte of a sequence.
fn ascii(body: &[u8]) -> Cow<'_, [u8]> {
    if body.is_ascii() {
        return Cow::Borrowed(body);
    }
    Cow::Owned(body.iter().copied().filter(u8::is_ascii).collect())
}

/// The same with the sign for what is no text, wherever it is none.
fn characters(body: &[u8]) -> Cow<'_, [u8]> {
    match std::str::from_utf8(body) {
        Ok(_) => Cow::Borrowed(body),
        Err(_) => Cow::Owned(String::from_utf8_lossy(body).into_owned().into_bytes()),
    }
}

/// A sequence without what does not belong into it, and the control characters that stood there.
/// `None` if there is nothing of it, which is nearly always so. A text is left as it is.
fn tidy(kind: Kind, raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if !is_text(kind) {
        return sequence::apart(kind, raw);
    }
    let (head, body, end) = sequence::parts(kind, raw, true);
    let ([first, .., last], true) = (head, head.len() > INTRODUCER) else {
        return None;
    };
    let controls = head[1..].iter().filter(|byte| **byte < 0x20);
    Some((
        controls.copied().collect(),
        [&[*first, *last], body, end].concat(),
    ))
}

/// What the text of a sequence is, which may be broken off or longer than we can look at.
///
/// Every rule holds for a start of the text as well, since some terminals stop earlier: once it is a
/// question, nothing behind it changes that.
fn sense(kind: Kind, raw: &[u8], whole: bool) -> Sense {
    let (_, body, _) = sequence::parts(kind, raw, whole);
    let text = plain(body);
    // What it is if there is no question in it so far.
    let open = if whole { Sense::Plain } else { Sense::Open };
    match kind {
        Kind::Osc => osc_sense(body, &text, open),
        Kind::Dcs => dcs_sense(&text, open),
        _ => match text.strip_prefix(b"G") {
            // Some terminals take an image in `ESC ^` and `ESC X`, too. No program sends it there.
            Some(_) if kind == Kind::Note => Sense::Asks,
            Some(image) => image_sense(image, open),
            // The shapes of characters, which Kitty is told and asked for.
            None if text.starts_with(b"25a1") => Sense::Asks,
            None if b"25a1".starts_with(&text) => open,
            None => Sense::Plain,
        },
    }
}

/// Questions for settings, and what is for one terminal only. Terminals differ in what they pass
/// over in front of the letter that says what it is.
fn dcs_sense(text: &[u8], open: Sense) -> Sense {
    // To `$` and anything but `q` xterm answers, too: that it does not know it.
    if text.starts_with(b"$") {
        return Sense::Asks;
    }
    let front = text.iter().take_while(|byte| (b' '..=b'?').contains(byte));
    let (front, text) = text.split_at(front.count());
    match text.first() {
        None => open,
        // An image, if there is nothing but numbers in front of it.
        Some(b'q') if front.iter().all(|byte| *byte >= b'0') => Sense::Plain,
        // `p` begins a drawing that can ask, and the talk of `tmux` with iTerm, and with `+` in
        // front of it changes what xterm says of itself. `@` is Kitty's own.
        Some(b'q' | b'Q' | b'p' | b'@') => Sense::Asks,
        _ => Sense::Plain,
    }
}

/// An image of Kitty, behind the `G`.
fn image_sense(text: &[u8], open: Sense) -> Sense {
    let (settings, data) = sequence::first_part(text);
    // A program that wants to know whether images can be shown sends a small one to try. Another
    // question is for what an image holds. Some terminals take a number for the letter it stands for.
    let is_right = |one: &[u8]| match one {
        [b'a', b'=', what @ ..] => matches!(what, b"t" | b"T" | b"p" | b"d" | b"f" | b"a" | b"c"),
        // Against the rules, it can hide from some terminals what stands behind it.
        [name, b'=', first, rest @ ..] => {
            let fits = |byte: &u8| byte.is_ascii_alphanumeric();
            name.is_ascii_alphabetic() && (fits(first) || *first == b'-') && rest.iter().all(fits)
        }
        _ => settings.is_empty(),
    };
    if !settings.split(|&byte| byte == b',').all(is_right) {
        Sense::Asks
    } else if data.is_none() {
        open
    } else {
        Sense::Plain
    }
}

fn osc_sense(body: &[u8], text: &[u8], open: Sense) -> Sense {
    let digits = body.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let number = match (digits, body.get(digits)) {
        (0, None) => return open,
        // The oldest titles begin with a letter, and the colours of the Linux console.
        (0, Some(b';' | b'A'..=b'Z' | b'a'..=b'z')) => return Sense::Plain,
        // No terminal reads fewer digits than this.
        (1..=5, None | Some(b';')) => sequence::decimal(&body[..digits]).unwrap_or_default(),
        // Where the number ends is not the same for all.
        _ => return Sense::Asks,
    };
    let rest = match sequence::first_part(text) {
        (_, Some(rest)) => rest,
        (_, None) if open == Sense::Open => return open,
        (_, None) => b"",
    };
    // `urxvt` takes what it cannot read for a question mark.
    let strange = text.len() < body.len();
    match number {
        // ConEmu runs these: something that can type, and a program.
        9 if matches!(first_number(rest), Some(6 | 7)) => Sense::Asks,
        9 if rest.iter().all(u8::is_ascii_digit) => open,
        // Titles, folders, links, notices, large text, and where a command begins.
        0..=2 | 7..=9 | 30 | 66 | 133 | 633 | 697 | 777 | 3008 => Sense::Plain,
        // Commands of GNU screen, and those of mlterm, some of which it answers.
        83 | 5379..=5383 => Sense::Asks,
        52 if has_question(rest) || !body.is_ascii() => Sense::Asks,
        52 => Sense::Clipboard,
        // Kitty reads the numbers of those that set a colour back in the same way. PuTTY does not
        // look at the character before the question mark, and no colour has one in it.
        4 | 5 | 10..=19 | 104..=119 | 7704 if strange || rest.contains(&b'?') => Sense::Asks,
        4 | 5 | 10..=19 | 104..=119 | 7704 => open,
        // Kitty answers a name that it does not know, too.
        21 if rest.split(|&byte| byte == b';').any(|one| !sets_color(one)) => Sense::Asks,
        21 => open,
        // What xterm can do, and files, the clipboard and what is dragged in Kitty.
        60..=62 | 72 | 5113 | 5522 | 5524 | 5525 => Sense::Asks,
        // Scrolling by less than a line, in Kitty.
        2254 if rest.windows(3).any(|some| some == b"a=q") => Sense::Asks,
        2254 => open,
        99 => {
            let (settings, text) = sequence::first_part(rest);
            let mut settings = settings.split(|&byte| byte == b':');
            if settings.any(|one| one.starts_with(b"p=?") || one.starts_with(b"p=alive")) {
                Sense::Asks
            } else if text.is_none() {
                open
            } else {
                Sense::Plain
            }
        }
        1337 => iterm_sense(rest, open),
        // Names of fonts in xterm, and in iTerm the same as 1337.
        50 if strange || rest.contains(&b'?') => Sense::Asks,
        50 => match iterm_sense(rest, open) {
            Sense::Plain => open,
            other => other,
        },
        // The question mark stands at the start for most, and behind a name for VTE.
        _ if rest.contains(&b'?') => Sense::Asks,
        _ if body.get(digits + 1).is_some_and(|first| !first.is_ascii()) => Sense::Asks,
        _ => open,
    }
}

/// The number up to the first `;`.
fn first_number(text: &[u8]) -> Option<u32> {
    sequence::decimal(sequence::first_part(text).0)
}

/// What iTerm does for a key of its own. It answers some of them, types something for others, and
/// copies what comes between two of them.
fn iterm_sense(text: &[u8], open: Sense) -> Sense {
    const ASKS: [&[u8]; 9] = [
        b"Report",
        b"RequestUpload",
        b"Capabilities",
        b"CopyToClipboard",
        b"EndCopy",
        b"SendConductor",
        b"it2ssh",
        b"wrap",
        b"Debug",
    ];
    if ASKS.iter().any(|key| text.starts_with(key)) {
        return Sense::Asks;
    }
    let Some(copy) = text.strip_prefix(b"Copy=") else {
        return if text.contains(&b'=') {
            Sense::Plain
        } else {
            open
        };
    };
    match copy.iter().position(|&byte| byte == b':') {
        // All of the text at once. Otherwise it comes in parts.
        Some(at) if matches!(&copy[..at], b"" | b"1") => Sense::Clipboard,
        None if open == Sense::Open => open,
        _ => Sense::Asks,
    }
}

/// Whether one of the parts is a question mark, or begins with one.
fn has_question(text: &[u8]) -> bool {
    text.split(|&byte| byte == b';')
        .any(|part| part.starts_with(b"?"))
}

/// Whether Kitty takes this for a colour that it has, and nothing to answer.
fn sets_color(one: &[u8]) -> bool {
    const NAMES: [&[u8]; 7] = [
        b"foreground",
        b"background",
        b"selection_foreground",
        b"selection_background",
        b"cursor",
        b"cursor_text",
        b"visual_bell",
    ];
    let mut parts = one.splitn(2, |&byte| byte == b'=');
    let (name, color) = (parts.next().unwrap_or_default(), parts.next());
    let is_known =
        NAMES.contains(&name) || sequence::decimal(name).is_some_and(|number| number < 256);
    one.is_empty() || (is_known && !color.is_some_and(|color| color.starts_with(b"?")))
}

/// A question in a text `ESC P`: its kind, and what it is about.
fn request(text: &[u8]) -> Option<(&[u8], &[u8])> {
    after_numbers(text).split_at_checked(2)
}

fn after_numbers(text: &[u8]) -> &[u8] {
    let numbers = text.iter().take_while(|byte| matches!(byte, b'0'..=b';'));
    &text[numbers.count()..]
}

/// A text as it passes. Each terminal has to see its end, and none may answer it.
fn hushed(kind: Kind, raw: &[u8], whole: bool) -> Cow<'_, [u8]> {
    let (head, body, end) = sequence::parts(kind, raw, whole);
    let right = end_for(raw, end);
    let body = match kind {
        Kind::Apc if plain(body).starts_with(b"G") => Cow::Owned(hushed_image(body)),
        Kind::Osc if first_number(body) == Some(99) => Cow::Owned(hushed_notice(body)),
        // In a title or a link there may be any letter. What is longer is an image, in ASCII.
        Kind::Osc if whole => characters(body),
        _ => ascii(body),
    };
    match body {
        // Nothing of it has changed.
        Cow::Borrowed(_) if right == end => Cow::Borrowed(raw),
        body => Cow::Owned([head, &body, right].concat()),
    }
}

/// An image of Kitty that nobody answers. Terminals say whether it could be shown, unless they are
/// told not to: Kitty if it has a number, and others always. The next part of an image can change
/// what the first one said about it.
fn hushed_image(body: &[u8]) -> Vec<u8> {
    let data = body.iter().position(|&byte| byte == b';');
    let (settings, data) = body.split_at(data.unwrap_or(body.len()));
    let settings = plain(settings);
    // The last word counts, for a terminal that reads all of them.
    let quiet: &[u8] = match settings.rsplit(|&byte| byte == b',').next() {
        Some(b"q=2" | b"Gq=2") => b"",
        Some(b"G") => b"q=2",
        _ => b",q=2",
    };
    [&settings, quiet, &ascii(data)].concat()
}

/// A notice of Kitty that does not tell when it is closed, which the terminal of every viewer would
/// do by itself. What the user does with it is told.
fn hushed_notice(body: &[u8]) -> Vec<u8> {
    let mut parts = body.splitn(3, |&byte| byte == b';');
    let mut all = parts.next().unwrap_or_default().to_vec();
    if let Some(settings) = parts.next() {
        let settings = plain(settings);
        let tells = |one: &&[u8]| one.trim_ascii_start().starts_with(b"c");
        let kept = settings.split(|&byte| byte == b':');
        let kept: Vec<&[u8]> = kept.filter(|one| !tells(one)).collect();
        all.push(b';');
        all.extend_from_slice(&kept.join(&b':'));
    }
    if let Some(text) = parts.next() {
        all.push(b';');
        all.extend_from_slice(&characters(text));
    }
    all
}

/// The end for a text that passes. What began with `ESC` is read by terminals that do not know an
/// end of one character, and would take what follows for more of the text.
fn end_for<'a>(raw: &[u8], end: &'a [u8]) -> &'a [u8] {
    if raw.first() == Some(&0x1b) && end == END {
        b"\x1b\\"
    } else {
        end
    }
}

/// Whether a broken sequence still waits for its end. Otherwise it was cancelled.
fn is_open(raw: &[u8]) -> bool {
    raw.last().is_none_or(|last| !CANCELS.contains(last))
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

    const QUESTIONS: [(&str, &str); 185] = [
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
        ("\x1b]62\x07", ""),
        ("\x1b]62;allowWindowOps\x1b\\", ""),
        ("\x1bP$\x1b\\", ""),
        ("\x1bP$18t\x1b\\", ""),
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
        ("\x1b[?2033h", ""),
        ("\x1b[?5522h", ""),
        // How keys are written, the looks of a part of the screen, and what was stored to be run.
        ("\x1b[>0g", ""),
        ("\x1b[?4g", ""),
        ("\x1b[1;1;1;1#|", ""),
        ("\x1b[1*z", ""),
        // The cursors of Kitty, and what it is told by its own programs.
        ("\x1b[> q", ""),
        ("\x1b[>100 q", ""),
        ("\x1b[>101; q", ""),
        ("\x1bP@kitty-cmd{\"cmd\":\"ls\"}\x1b\\", ""),
        ("\x1bP@kitty-echo|aGk=\x1b\\", ""),
        ("\x1bP@kitty-ssh|aGk=\x1b\\", ""),
        ("\x1b]72;t=q\x1b\\", ""),
        ("\x1b]99;p=alive;\x1b\\", ""),
        ("\x1b]2254;a=q:e=d\x1b\\", ""),
        ("\x1b]5113;ac=send;id=1\x1b\\", ""),
        ("\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\", ""),
        ("\x1b]5522;type=write\x1b\\", ""),
        ("\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGk=\x1b\\", ""),
        ("\x1b]7501;?\x1b\\", ""),
        ("\x1b]21;foreground=red;no_such_name\x1b\\", ""),
        ("\x1b_Ga=r,i=1;AAAA\x1b\\", ""),
        ("\x1b_25a1;s\x1b\\", ""),
        // Ways to the clipboard in parts, and what iTerm types for the program.
        ("\x1b]1337;CopyToClipboard=general\x07", ""),
        ("\x1b]1337;EndCopy\x07", ""),
        ("\x1b]1337;Copy=2;abc:\x07", ""),
        ("\x1b]1337;Copy=3;abc:aGk=\x07", ""),
        ("\x1b]50;CopyToClipboard=find\x07", ""),
        ("\x1b]1337;ReportVariable=c2Vzc2lvbi5uYW1l\x07", ""),
        ("\x1b]1337;ReportWindowFrame\x07", ""),
        ("\x1b]1337;Capabilities\x07", ""),
        ("\x1b]1337;SendConductor=a\x07", ""),
        ("\x1b]1337;it2ssh=a\x07", ""),
        // What the window system keeps about the window, and what other terminals tell.
        ("\x1b]3;?WM_CLASS\x07", ""),
        ("\x1b]50;?1\x07", ""),
        ("\x1b]60\x07", ""),
        ("\x1b]61;allowWindowOps\x07", ""),
        ("\x1b]702;?\x07", ""),
        ("\x1b]7704;1;?\x07", ""),
        ("\x1b]7771;?;20ac\x07", ""),
        // Drawings that can ask.
        ("\x1bP0pR(P)\x1b\\", ""),
        // Against the rules, and still answered by some terminal.
        ("\x1b[6 n", ""),
        ("\x1b[?2004 $p", ""),
        ("\x1b[?c", ""),
        ("\x1b[?0;5c", ""),
        ("\x1b[18 t", ""),
        ("\x1b[1 8t", ""),
        ("\x1b[1:8t", ""),
        ("\x1b[1:4$t", ""),
        ("\x1b[? 4m", ""),
        ("\x1b[21;1;1;1;7$t", ""),
        ("\x1b[*x", ""),
        ("\x1b]110;#111;?\x1b\\", ""),
        ("\x1b]117;?\x07", ""),
        // PuTTY does not look at the character in front of the question mark.
        ("\x1b]4;a?\x07", ""),
        ("\x1b]4; ?\x1b\\", ""),
        ("\x1b]4;1;#?\x07", ""),
        ("\x1b]11; ?\x1b\\", ""),
        ("\x1b]104;a?\x07", ""),
        ("\x1b[>6n", ""),
        ("\x1b[!c", ""),
        ("\x1b[>4$p", ""),
        ("\x1b[:18t", ""),
        ("\x1b[65536h", ""),
        ("\x1b[65056h", ""),
        ("\x1b[?1:2048h", ""),
        ("\x1b[?2048$h", ""),
        // Konsole looks at no mark here, and neither it nor mlterm at what stands behind it.
        ("\x1b[<c", ""),
        ("\x1b[<0c", ""),
        ("\x1b[2*y", ""),
        ("\x1b[?2*y", ""),
        ("\x1b[>2;1*y", ""),
        ("\x1b[>!q", ""),
        ("\x1b[>0/q", ""),
        ("\x1b[>29;2:3:4 q", ""),
        ("\x1b[>0;4 q", ""),
        ("\x1b[=!c", ""),
        // VTE and mlterm say that they have been reset, and foot how a mode is set.
        ("\x1b[+p", ""),
        ("\x1b[1+p", ""),
        ("\x1b[?2004p", ""),
        ("\x1b[?6;1p", ""),
        // Where a locator is that has left its place.
        ("\x1b[9;9;9;9'w", ""),
        // Behind these, xterm is still inside of the sequence.
        ("\x1b[6u", ""),
        ("\x1b[;u", ""),
        ("\x1b[0;6u", ""),
        // What VTE keeps by name, and the commands of mlterm and others.
        ("\x1b]666;vte.cwd?\x1b\\", ""),
        ("\x1b]666;a=b;vte.cwd?\x07", ""),
        ("\x1b]83;echo\x07", ""),
        ("\x1b]5379;zmodem_start\x07", ""),
        ("\x1b]5380;encoding\x07", ""),
        ("\x1b]5383;encoding\x1b\\", ""),
        ("\x1b]9;6;Print(1)\x07", ""),
        ("\x1b]9;7;cmd\x07", ""),
        // What mlterm passes over in front of a question, and what belongs to other terminals.
        ("\x1bP?$qm\x1b\\", ""),
        ("\x1bP1>+q544e\x1b\\", ""),
        ("\x1bP$q\x1b\\", "\x1bP0$r\x1b\\"),
        // Images that ask in other ways, or where other terminals look for them.
        ("\x1b_Ga=113,i=5,s=1,v=1,f=24,q=2;AAAA\x1b\\", ""),
        ("\x1b_Ga=T,a=q,i=5;AAAA\x1b\\", ""),
        ("\x1b_Gi=3,,a=T;AAAA\x1b\\", ""),
        ("\x1b_Gi=3,P$,a=T;AAAA\x1b\\", ""),
        ("\x1b^Ga=T,i=3;AAAA\x1b\\", ""),
        ("\x1bXGa=q,i=3;AAAA\x1b\\", ""),
        // Some terminals would read byte by byte from here on.
        ("\x1b%@", ""),
        ("\x1b%/B", ""),
    ];

    /// What nobody answers.
    const OTHERS: [&str; 77] = [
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
        "\x1b]104;1;2\x07",
        "\x1b]110\x07",
        "\x1b[3 t",
        "\x1b]11;#102030\x1b\\",
        "\x1b]22;pointer\x1b\\",
        "\x1b]1337;SetMark\x07",
        "\x1bPq#0;2;0;0;0#0!9~-\x1b\\",
        "\x1b_Ga=T,f=24,s=1,v=1,q=2;AAAA\x1b\\",
        "\x1b]66;s=2;large?\x07",
        "\x1b]666;vte.cwd=a\x1b\\",
        "\x1b]3008;start=a?\x1b\\",
        "\x1b]9;a notice; or not?\x07",
        "\x1b^a note\x1b\\",
        "\x1b[>4n",
        "\x1b[0;1;31m",
        "\x1b%G",
        "\x1b[3;4'z",
        "\x1b[1;1;2;2;1;3;3;1$v",
        "\x1b[88;1;1;2;2$x",
        "\x1b[80$|",
        "\x1b[61\"p",
        "\x1b[1\"q",
        "\x1b[>1p",
        "\x1b[3g",
        "\x1b[9;1t",
        "\x1b]lan old title\x1b\\",
        "\x1b]2;caf\u{e9}\x07",
        "\x1b]3;WM_NAME=a\x07",
        "\x1b]21;foreground=red;12=#111;cursor\x1b\\",
        "\x1b]50;CursorShape=1\x07",
        "\x1b]99;i=1:d=0:p=title;Done?\x1b\\",
        "\x1b]633;P;Cwd=/home/me\x07",
        "\x1b]1337;File=inline=1:AAAA\x07",
        "\x1b]1337;Copy=:aGk=\x07",
        "\x1b]2254;a=d:i=1\x1b\\",
        "\x1b_Ga=T,i=3,f=24,s=1,v=1,q=2;AAAA\x1b\\",
        "\x1bP1$r0m\x1b\\",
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
        const BITS: [&str; 46] = [
            "\x1b",
            "[",
            "\x1b[",
            "\x1b]",
            "\x1bP",
            "\x1b_",
            "\x1b^",
            "\\",
            "\x1b\\",
            "\x07",
            "\x18",
            "\x1a",
            "6",
            "n",
            "c",
            "?",
            ";",
            "4;1;",
            "10;",
            "52;c;",
            "$q",
            "+q",
            "m",
            "$",
            "p",
            "u",
            ">",
            "q",
            "Ga=q",
            ",",
            ":",
            "\n",
            "\u{9b}",
            "\u{9d}",
            "\u{9c}",
            "a",
            "0",
            "\0",
            "\x05",
            "\u{feff}",
            "1337;",
            "Copy=",
            "Ga=T,i=1;",
            "50;",
            "11",
            "2;",
        ];
        for seed in 0..10_000 {
            let mut chance = Chance::new(seed + 1_000_000);
            let mut bytes = Vec::new();
            for _ in 0..1 + chance.below(40) {
                match chance.below(12) {
                    0 => bytes
                        .extend_from_slice(QUESTIONS[chance.below(QUESTIONS.len())].0.as_bytes()),
                    1 => bytes.extend_from_slice(OTHERS[chance.below(OTHERS.len())].as_bytes()),
                    2 => bytes.push(chance.below(256) as u8),
                    // What control characters can be made of.
                    3 => bytes.push(b"\xc2\x9b\x9d\xe2\x80\x05"[chance.below(6)]),
                    _ => bytes.extend_from_slice(BITS[chance.below(BITS.len())].as_bytes()),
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
            ("\x1b]4;1;#111;2;a?\x07", "\x1b]4;1;#111\x07"),
            ("\x1b]10;#111; ?\x07", "\x1b]10;#111\x07"),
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
            ("\x1b[1\x05;2m", "\x1b[1;2m"),
            ("\x1b[\n>2t", "\n\x1b[>2t"),
            ("\x1b[\n\x05\x7f?2004h", "\n\x1b[?2004h"),
            ("\x1b\x05]2;a\x07", "\x1b]2;a\x07"),
            ("\x1b\n]2;a\x07", "\n\x1b]2;a\x07"),
            ("\x1b[1\n;\u{e9}2m", "\n\x1b[1;2m"),
            ("\x1b(\u{e9}0", "\x1b(0"),
            // So do these, for a program that sends files, and Konsole answers.
            ("**\x18B0100", "**\0B0100"),
            ("\x1b[1\x18B00", "B00"),
            // Nothing of what is broken off, but what worked before.
            ("\x1b[1\x05\n\x18m", "\nm"),
            ("\x1b\r\x1b[1m", "\r\x1b[1m"),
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
        let long = format!("\x1bP0;1q{}", "~".repeat(20_000));
        for (broken, question, left) in [
            ("\x1b[3", "\x1b[6n", ""),
            ("\x1b]2;half a title", "\x1b[c", ""),
            ("\x1bPq~~", "\x1b]11;?\x07", ""),
            ("\x1b", "\x1b[5n", ""),
            // What has passed already is ended.
            (&long, "\x1b[6n", "\x1b\\"),
        ] {
            let bytes = [broken, question, "1m\x07text"].concat();
            let started = if left.is_empty() { "" } else { broken };
            for cut in (0..=bytes.len()).step_by(1 + bytes.len() / 100) {
                let bytes = bytes.as_bytes();
                let (out, answers) = pass(&mut filter(), &[&bytes[..cut], &bytes[cut..]]);
                assert_eq!(
                    shown(&out),
                    shown([started, left, "1m\x07text"].concat().as_bytes())
                );
                assert!(!answers.is_empty());
                let mut screen = Screen::new(20, 2, 0);
                screen.feed(&out);
                assert_eq!(screen.text(0), "1mtext");
            }
        }
    }

    /// Some terminals are still in it after a cancel, or read on behind a sequence inside of it.
    #[test]
    fn a_sequence_that_is_broken_off_never_passes() {
        for broken in [
            "\x1b",
            "\x1b[",
            "\x1b[?",
            "\x1b[1;31",
            "\x1b[>4",
            "\x1b[6 ",
            "\x1b(",
            "\x1b #",
            "\u{9b}1",
            "\x1b]2;a title",
            "\x1b]8;;http://nas.example/",
            "\x1bPq~~",
            "\x1b_Ga=T;AA",
            "\x1b^a note",
        ] {
            for end in [
                "\x18",
                "\x1a",
                "\x1b[1m",
                "\x1b_a\x1b\\",
                "\x1b\\",
                "\u{9b}1m",
            ] {
                let is_text =
                    ["\x1b]", "\x1bP", "\x1b_", "\x1b^"].map(|start| broken.starts_with(start));
                if end == "\x1b\\" && is_text.contains(&true) {
                    // It ends there and is whole.
                    continue;
                }
                let bytes = ["a", broken, end, "6n"].concat();
                for length in [1, 2, 1 << 20] {
                    let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                    let (out, answers) = pass(&mut filter(), &parts);
                    let end = end.trim_matches(['\x18', '\x1a']);
                    assert_eq!(shown(&out), shown(["a", end, "6n"].concat().as_bytes()));
                    assert!(answers.is_empty());
                }
            }
        }
        // An ssh client gets its bytes as they are.
        let bytes = b"a\x1b[\x186n\x1b]2;a\x1b[1m";
        let (out, _) = pass(&mut Filter::for_ssh(), &[bytes]);
        assert_eq!(shown(&out), shown(bytes));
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
            // Kitty does not take these for broken off, and goes on with what follows.
            "\x1b]1",
            "\x1b]11",
            "\x1b]11;",
            "\x1b]4;1;#111;1",
            "\x1b]1337;",
            "\x1b]1337;Copy=:aGk=",
            "\x1b]777",
            "\x1bP",
            "\x1bP$",
            "\x1bP@kitty",
            "\x1b_",
            "\x1b_Ga=T,i=3",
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
            assert_eq!(shown(&out), shown(b"1m"));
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

    /// Nothing of it reaches a viewer, wherever it is cut. Says what the program is told.
    #[track_caller]
    fn refused(bytes: &[u8]) -> String {
        let whole = [b"a", bytes, b"b"].concat();
        let (out, answers) = pass(&mut filter(), &[&whole]);
        assert_eq!(shown(&out), "ab", "{}", shown(&whole));
        for length in [1, 7, 8191] {
            let parts: Vec<&[u8]> = whole.chunks(length).collect();
            let (out, again) = pass(&mut filter(), &parts);
            assert_eq!(shown(&out), "ab", "{}, in parts of {length}", shown(&whole));
            assert_eq!(shown(&again), shown(&answers));
        }
        shown(&answers)
    }

    /// Terminals count on through zeros in front of a number.
    #[test]
    fn zeros_in_front_of_a_number_hide_no_question() {
        for count in [1, 2, 3, 4, 8, 10, 100, 8_000, 20_000] {
            let zeros = "0".repeat(count);
            for (number, text, answer) in [
                ("4", "1;?", "\x1b]4;1;rgb:cdcd/0000/0000\x07"),
                ("10", "?", "\x1b]10;rgb:e5e5/e5e5/e5e5\x07"),
                ("11", "?", "\x1b]11;rgb:0000/0000/0000\x07"),
                ("52", "c;?", "\x1b]52;c;\x07"),
            ] {
                let told = refused(format!("\x1b]{zeros}{number};{text}\x07").as_bytes());
                // One that is longer than what is looked at gets no answer.
                if count <= 8_000 {
                    assert_eq!(told, shown(answer.as_bytes()), "{count} zeros, {number}");
                }
            }
            // A few are still a number that every terminal reads alike.
            for (number, text) in [("4", "1;#111"), ("10", "#111"), ("52", "c;aGk=")] {
                let write = format!("\x1b]{zeros}{number};{text}\x07");
                if count + number.len() > 5 {
                    assert_eq!(refused(write.as_bytes()), "");
                    continue;
                }
                let mut filter = filter();
                let (out, _) = pass(&mut filter, &[write.as_bytes()]);
                assert_eq!(shown(&out), shown(write.as_bytes()));
                assert_eq!(filter.clipboard().len(), usize::from(number == "52"));
            }
        }
        // The limit for the clipboard holds for it as well.
        let long = format!("\x1b]0000000052;c;{}\x07", "QUJD".repeat(300_000));
        assert_eq!(refused(long.as_bytes()), "");
        // Numbers that grow beyond what a terminal counts begin again at 0 for some.
        for number in ["4294967307", "4294967348", "18446744073709551668"] {
            for text in ["?", "c;?", "c;aGk="] {
                refused(format!("\x1b]{number};{text}\x07").as_bytes());
            }
        }
    }

    /// Some terminals pass over what is no text, and some stop at a zero.
    #[test]
    fn characters_that_some_terminals_do_not_count_hide_no_question() {
        for bytes in [
            &b"\x1b]\xff52;c;?\x07"[..],
            b"\x1b]5\xff2;c;?\x07",
            b"\x1b]52;c;\xff?\x07",
            b"\x1b]52;\xe2\x82;?\x07",
            b"\x1b]11;\xff?\x07",
            b"\x1b]11;?\xff\x07",
            b"\x1b]4;1;\x80?\x1b\\",
            b"\x1bP\x80$qm\x1b\\",
            b"\x1bP$\xfeqm\x1b\\",
            b"\x1bP+\xc3q544e\x1b\\",
            b"\x1b_G\xffa=q\x1b\\",
            b"\x1b_Ga\xf5=q;\x1b\\",
            // A mark for the order of bytes, and other characters.
            "\x1b]1\u{feff}1;?\x07".as_bytes(),
            "\x1b]11;\u{feff}?\x07".as_bytes(),
            "\x1b]52;c;\u{e9}?\x07".as_bytes(),
            "\x1bP\u{feff}$qm\x1b\\".as_bytes(),
            // What comes behind a zero is nothing to xterm.
            b"\x1b]11;?\x00x\x07",
            b"\x1b]4;1;?\x00x\x07",
            b"\x1b]60\x001;x\x07",
            b"\x1b]52;c;?\x00x\x07",
            b"\x1bP$qm\x00x\x1b\\",
            // Kitty ends every text at a bell.
            b"\x1bP$qm\x07x\x1b\\",
            b"\x1b_Ga=q\x07x\x1b\\",
            // And `urxvt` takes what it cannot read for a question mark.
            b"\x1b]4;1;\x80\x1b\\",
            b"\x1b]11;\xe9\x07",
            b"\x1b]702;\xff\x07",
            b"\x1b]52;c;\xff\x07",
            b"\x1b]52;\xffc;aGk=\x07",
        ] {
            refused(bytes);
        }
        // A number with something else in it is a number to some only.
        for bytes in [
            &b"\x1b]\xff52;c;aGk=\x07"[..],
            b"\x1b]5\xff2;c;aGk=\x07",
            b"\x1b]52\x010;aGk=\x07",
            b"\x1b]52a;aGk=\x07",
            b"\x1b] 52;c;aGk=\x07",
            "\x1b]5\u{feff}2;c;aGk=\x07".as_bytes(),
            "\x1b]52\u{e9};c;aGk=\x07".as_bytes(),
        ] {
            assert_eq!(refused(bytes), "", "{}", shown(bytes));
        }
        // In the text it changes nothing of where the text goes.
        for bytes in [
            &b"\x1b]52;c;aGk=\x00?\x07"[..],
            b"\x1b]52;c;aGk=\naGk=\n\x07",
        ] {
            let mut filter = filter();
            let (out, answers) = pass(&mut filter, &[bytes]);
            assert_eq!(
                (shown(&out), shown(&answers)),
                (shown(bytes), String::new())
            );
            let all = Range {
                start: 0,
                end: bytes.len(),
            };
            assert_eq!(filter.clipboard(), [all], "{}", shown(bytes));
        }
    }

    /// Some terminals read the numbers of `ESC [` in another way, or look at less of it.
    #[test]
    fn numbers_against_the_rules_hide_no_question() {
        let zeros = "0".repeat(20);
        for bytes in [
            format!("\x1b[{zeros}18t"),
            "\x1b[4294967314t".to_string(),
            "\x1b[65554t".to_string(),
            format!("\x1b[{}18t", ":".repeat(3)),
            format!("\x1b[?{zeros}2048h"),
            "\x1b[?4294969344h".to_string(),
            format!("\x1b[?{}2048h", "7;".repeat(40)),
            format!("\x1b[>{zeros}100 q"),
            format!("\x1b[{zeros}6n"),
            "\x1b[?1;:2048h".to_string(),
            "\x1b[>65056h".to_string(),
        ] {
            refused(bytes.as_bytes());
        }
        // An ordinary one may have a few zeros.
        for bytes in ["\x1b[?0002004h", "\x1b[008;24;80t", "\x1b[?1;1000;1006h"] {
            let (out, _) = pass(&mut filter(), &[bytes.as_bytes()]);
            assert_eq!(shown(&out), shown(bytes.as_bytes()));
        }
    }

    /// Not every terminal ends a text at the one character that stands for `ESC \`.
    #[test]
    fn a_text_that_passes_ends_for_every_terminal() {
        let long = "a".repeat(20_000);
        for (bytes, wanted) in [
            ("\x1b]2;a\u{9c}b", "\x1b]2;a\x1b\\b"),
            ("\x1b]11;#111\u{9c};?\x07", "\x1b]11;#111\x1b\\;?\x07"),
            ("\x1b]52;c;aGk=\u{9c}b", "\x1b]52;c;aGk=\x1b\\b"),
            ("\x1bPq~\u{9c}b", "\x1bPq~\x1b\\b"),
            ("\x1b_Ga=T;AA\u{9c}b", "\x1b_Ga=T,q=2;AA\x1b\\b"),
            ("\x1b^a\u{9c}b", "\x1b^a\x1b\\b"),
            ("\x1b]4;1;?;2;#111\u{9c}b", "\x1b]4;2;#111\x1b\\b"),
            // Who knows one of these characters knows the other one.
            ("\u{9d}2;a\u{9c}b", "\u{9d}2;a\u{9c}b"),
            (
                &format!("\x1b]2;{long}\u{9c}b"),
                &format!("\x1b]2;{long}\x1b\\b"),
            ),
            (
                &format!("\u{9d}2;{long}\u{9c}b"),
                &format!("\u{9d}2;{long}\u{9c}b"),
            ),
        ] {
            for length in [1, 7, 8192, 1 << 20] {
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, _) = pass(&mut filter(), &parts);
                assert_eq!(shown(&out), shown(wanted.as_bytes()), "{length}");
            }
        }
        // An ssh client gets its bytes as they are.
        let mut ssh = Filter::for_ssh();
        let bytes = format!("\x1b]2;a\u{9c}b\x1b_Gi=1;AA\x1b\\\x1b]2;{long}\u{9c}b");
        assert_eq!(
            shown(&pass(&mut ssh, &[bytes.as_bytes()]).0),
            shown(bytes.as_bytes())
        );
    }

    /// Kitty says for every image with a number whether it could be shown.
    #[test]
    fn an_image_that_would_be_answered_is_told_to_be_quiet() {
        let long = "A".repeat(20_000);
        for (bytes, wanted) in [
            ("\x1b_Ga=T,i=3;AA\x1b\\", "\x1b_Ga=T,i=3,q=2;AA\x1b\\"),
            ("\x1b_GI=3,q=1;AA\x1b\\", "\x1b_GI=3,q=1,q=2;AA\x1b\\"),
            ("\x1b_Gm=0,q=1;AA\x1b\\", "\x1b_Gm=0,q=1,q=2;AA\x1b\\"),
            ("\x1b_Ga=p,i=3\x1b\\", "\x1b_Ga=p,i=3,q=2\x1b\\"),
            ("\x1b_Ga=p,i=3\u{9c}", "\x1b_Ga=p,i=3,q=2\x1b\\"),
            (
                "\x1b_Ga=T,\0i=3\u{e9};A\0A\x1b\\",
                "\x1b_Ga=T,i=3,q=2;A\0A\x1b\\",
            ),
            ("\x1b_Gi=3,q=2\0;AA\x1b\\", "\x1b_Gi=3,q=2;AA\x1b\\"),
            (
                "\x1b_Ga=T,q=2,i=3;AA\x1b\\",
                "\x1b_Ga=T,q=2,i=3,q=2;AA\x1b\\",
            ),
            // Konsole and others say it for those without a number, too.
            ("\x1b_Ga=T,s=1;i=3\x1b\\", "\x1b_Ga=T,s=1,q=2;i=3\x1b\\"),
            ("\x1b_Gm=0;AA\x1b\\", "\x1b_Gm=0,q=2;AA\x1b\\"),
            ("\x1b_G;AA\x1b\\", "\x1b_Gq=2;AA\x1b\\"),
            (
                &format!("\x1b_Ga=t;{long}\x1b\\"),
                &format!("\x1b_Ga=t,q=2;{long}\x1b\\"),
            ),
            // Nobody answers these.
            ("\x1b_Ga=T,i=3,q=2;AA\x1b\\", "\x1b_Ga=T,i=3,q=2;AA\x1b\\"),
            ("\x1b_Gq=2,m=0;AA\x1b\\", "\x1b_Gq=2,m=0,q=2;AA\x1b\\"),
            ("\x1b_Gq=2;AA\x1b\\", "\x1b_Gq=2;AA\x1b\\"),
            (
                &format!("\x1b_Ga=T,i=3;{long}\x1b\\"),
                &format!("\x1b_Ga=T,i=3,q=2;{long}\x1b\\"),
            ),
            (
                &format!("\x1b_Ga=T,i=3;{long}\x18"),
                &format!("\x1b_Ga=T,i=3,q=2;{long}\x18\x1b\\"),
            ),
        ] {
            for length in [1, 7, 8192, 1 << 20] {
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, answers) = pass(&mut filter(), &parts);
                assert_eq!(shown(&out), shown(wanted.as_bytes()), "{length}");
                assert!(answers.is_empty());
            }
        }
    }

    /// The terminal of every viewer would tell by itself when it is closed.
    #[test]
    fn a_notice_does_not_say_when_it_is_closed() {
        let long = "a".repeat(20_000);
        for (bytes, wanted) in [
            ("\x1b]99;c=1;a\x07", "\x1b]99;;a\x07"),
            ("\x1b]99;i=1:c=1;a\x1b\\", "\x1b]99;i=1;a\x1b\\"),
            (
                "\x1b]99;c=1:i=1:c=1:a=report:d=0;c=1:\u{e9}?\x07",
                "\x1b]99;i=1:a=report:d=0;c=1:\u{e9}?\x07",
            ),
            ("\x1b]099;i=1:\0c\n=1;a\u{9c}", "\x1b]099;i=1;a\x1b\\"),
            ("\x1b]99;i=1:c=1\x07", "\x1b]99;i=1\x07"),
            (
                &format!("\x1b]99;i=1:c=1;{long}\x07"),
                &format!("\x1b]99;i=1;{long}\x07"),
            ),
            // The user closes it or opens it, and that is told.
            ("\x1b]99;i=1:a=report;a\x07", "\x1b]99;i=1:a=report;a\x07"),
            ("\x1b]99\x07", "\x1b]99\x07"),
        ] {
            for length in [1, 7, 8192, 1 << 20] {
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, answers) = pass(&mut filter(), &parts);
                assert_eq!(shown(&out), shown(wanted.as_bytes()), "{length}");
                assert!(answers.is_empty());
            }
        }
    }

    /// Ghostty takes each byte from 0x80 to 0x9F for a control character within a sequence, also
    /// one that is the inside of a letter, and mlterm one that is no text. All of it is text, or
    /// what stands for what is none, and in sequences there is only ASCII but for titles and links.
    #[test]
    fn no_byte_that_passes_is_a_control_character_by_itself() {
        let long = "z".repeat(9_000);
        for byte in 0x80..=0xff_u8 {
            let letter = [0xe4, 0xb8, byte & 0xbf];
            for inside in [&[byte][..], &letter] {
                for (before, behind) in [
                    ("a", "6n"),
                    ("a\x1b[1", ";2m"),
                    ("a\x1b", "(B"),
                    ("a\x1b(", "Bb"),
                    ("a\x1bPz", "6n\x1b\\b"),
                    ("a\x1bPq", "$qm\x1b\\b"),
                    ("a\x1b_z", "6n\x1b\\b"),
                    ("a\x1b_Ga=T,f=24;", "6n\x1b\\b"),
                    ("a\x1b^z", "Ga=q;\x1b\\b"),
                    ("a\x1bXz", "11;?\x1b\\b"),
                    ("a\x1b]2;", "6n\x07b"),
                    (&format!("a\x1bPq{long}"), "6n\x1b\\b"),
                    (&format!("a\x1b_Ga=T;{long}"), "6n\x1b\\b"),
                    (&format!("a\x1b^z{long}"), "6n\x1b\\b"),
                    (&format!("a\x1b]2;{long}"), "6n\x07b"),
                ] {
                    if before.len() > 9_000 && !(0x90..0xa0).contains(&byte) {
                        continue;
                    }
                    let bytes = [before.as_bytes(), inside, behind.as_bytes()].concat();
                    let (out, _) = pass(&mut filter(), &[&bytes]);
                    let what = format!("{before:.9?} {inside:x?} {behind:?}");
                    let text = std::str::from_utf8(&out);
                    let text = text.unwrap_or_else(|_| panic!("{what}: {}", shown(&out)));
                    // Only text and titles have other characters.
                    for sequence in text.split('\x1b').skip(1) {
                        let may = ["]2;", "\\", "(B"].map(|start| sequence.starts_with(start));
                        assert!(sequence.is_ascii() || may.contains(&true), "{what}");
                    }
                    for length in [1, 2, 8192] {
                        let parts: Vec<&[u8]> = bytes.chunks(length).collect();
                        if bytes.len() < 1000 || length > 2 {
                            assert_eq!(shown(&pass(&mut filter(), &parts).0), shown(&out));
                        }
                    }
                }
            }
        }
        // Letters stay, and each thing that is no text becomes one sign.
        let (out, _) = pass(
            &mut filter(),
            &[b"\xc3\xa9\xe9\xe4\xb8\x9b\xe4\xb8\x9b\x9b \xf0\x9f\x98"],
        );
        assert_eq!(
            shown(&out),
            shown("\u{e9}\u{fffd}\u{4e1b}\u{4e1b}\u{fffd} ".as_bytes())
        );
        // An ssh client gets its bytes as they are.
        let bytes = b"\x9b6n\x1bP\x9b6n\x1b\\\xe9\x18B00\x1b%@";
        assert_eq!(
            shown(&pass(&mut Filter::for_ssh(), &[bytes]).0),
            shown(bytes)
        );
    }

    /// With these last characters some terminal asks for something, whatever stands beside them.
    #[test]
    fn of_what_looks_like_a_question_only_a_few_forms_pass() {
        let listed = [
            "?c", ">n", "g", "S", "m", ">m", "!p", "\"p", "#p", ">p", "q", " q", "\"q", "#q", "t",
            " t", "$t", ">t", "u", "<u", "=u", ">u", "$v", "$z", "'z", "$|", "*|", "$x", "*x",
        ];
        for last in "cgmnpqRStuvwxyz|".chars() {
            for mark in ["", "<", "=", ">", "?"] {
                for between in std::iter::once(String::new()).chain((' '..='/').map(String::from)) {
                    let form = format!("{mark}{between}{last}");
                    let number = if last == 'u' && mark.is_empty() {
                        ""
                    } else {
                        "2"
                    };
                    let bytes = format!("\x1b[{mark}{number}{between}{last}");
                    let (out, _) = pass(&mut filter(), &[bytes.as_bytes()]);
                    let right = if listed.contains(&&*form) {
                        &*bytes
                    } else {
                        ""
                    };
                    assert_eq!(shown(&out), shown(right.as_bytes()), "{bytes:?}");
                }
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
        let other = format!("\x1b]1337;Copy=:{}\x07", "QUJD".repeat(5_000));
        for write in [
            "\x1b]52;c;aGVsbG8=\x07",
            "\u{9d}52;p;aGk=\u{9c}",
            "\x1b]1337;Copy=:aGk=\x07",
            "\x1b]1337;Copy=1:aGk=\x1b\\",
            "\x1b]50;Copy=:aGk=\x07",
            &long,
            &other,
        ] {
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
        for (before, behind, left) in [
            (&b"\x1b]11"[..], &b";?\x07"[..], &b";?\x07"[..]),
            (b"\x1b]2;a", b";?\x07", b";?\x07"),
            (b"\x1b[3", b"6n", b"6n"),
            (b"\xc2", b"\x9b6n", "\u{fffd}\u{fffd}6n".as_bytes()),
        ] {
            let bytes = [before, b"\x1b]52;c;aGk=\x07", behind].concat();
            let (out, _) = pass(&mut filter, &[&bytes]);
            let [range] = filter.clipboard() else {
                panic!("there is one");
            };
            assert_eq!(shown(&out[range.clone()]), shown(b"\x1b]52;c;aGk=\x07"));
            let others = [&out[..range.start], &out[range.end..]].concat();
            assert_eq!(shown(&others), shown(left));
        }
    }

    #[test]
    fn a_clipboard_takes_100_kib_and_no_more() {
        for start in ["\x1b]52;c;", "\x1b]1337;Copy=:"] {
            let write =
                |length: usize| format!("{start}{}\x07", "A".repeat(length - start.len() - 1));
            let (most, more) = (write(CLIPBOARD), write(CLIPBOARD + 1));
            for length in [1000, 200_000] {
                let bytes = ["a", &most, "b", &more, "c"].concat();
                let parts: Vec<&[u8]> = bytes.as_bytes().chunks(length).collect();
                let (out, answers) = pass(&mut filter(), &parts);
                assert!(out == ["a", &most, "bc"].concat().as_bytes());
                assert!(answers.is_empty());
            }
        }
    }

    #[test]
    fn long_images_pass_and_long_questions_do_not() {
        for (start, end) in [
            ("\x1bPq", "\x1b\\"),
            ("\x1bP0;1;0q", "\x1b\\"),
            ("\x1b]1337;File=inline=1:", "\x07"),
            ("\x1b_Gf=24,a=T,q=2;", "\x1b\\"),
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

    /// Most of an image has passed when the program ends in the middle of it. What a viewer gets
    /// later would be more of it, if nothing ended it.
    #[test]
    fn a_long_sequence_ends_with_the_program() {
        let long = "~".repeat(20_000);
        for (start, left) in [
            ("\x1bPq", "\x1b\\"),
            ("\x1b_Ga=T,q=2;", "\x1b\\"),
            ("\x1b]2;", "\x1b\\"),
            ("\u{9d}2;", "\x1b\\"),
            // Nothing of these has passed.
            ("\x1b]52;c;", ""),
            ("\x1bP+q", ""),
        ] {
            let mut filter = filter();
            let mut screen = Screen::new(20, 2, 1000);
            let (mut out, mut answers) = (Vec::new(), Vec::new());
            let bytes = [start, &long].concat();
            filter.pass(bytes.as_bytes(), &mut screen, &mut out, &mut answers);
            let passed = if left.is_empty() { "" } else { &bytes };
            assert!(out == passed.as_bytes(), "{start:?}");
            out.clear();
            filter.finish(&mut screen, &mut out);
            assert_eq!(shown(&out), shown(left.as_bytes()), "{start:?}");
            // Also for a viewer that comes later.
            let empty = Screen::new(20, 2, 1000).snapshot(0);
            assert_eq!(shown(&screen.snapshot(0)), shown(&empty), "{start:?}");
            out.clear();
            filter.pass(b"a", &mut screen, &mut out, &mut answers);
            filter.finish(&mut screen, &mut out);
            assert_eq!((shown(&out), screen.text(0)), ("a".into(), "a".into()));
        }
        // An ssh client gets what the program has sent, and nothing else.
        let mut filter = Filter {
            windows: true,
            ..Filter::for_ssh()
        };
        let mut screen = Screen::new(20, 2, 0);
        let (mut out, mut answers) = (Vec::new(), Vec::new());
        let bytes = format!("\x1bPq{long}\x1b");
        filter.pass(bytes.as_bytes(), &mut screen, &mut out, &mut answers);
        filter.finish(&mut screen, &mut out);
        assert!(out == bytes.as_bytes());
    }
}
