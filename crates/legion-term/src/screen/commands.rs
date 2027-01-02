//! What the control characters and sequences do that are not text.

use alacritty_terminal::grid::{Cursor, Dimensions};
use alacritty_terminal::term::cell::{Cell, Hyperlink};
use alacritty_terminal::vte::ansi::{CharsetIndex, StandardCharset};

use super::canvas::{Canvas, Links, OTHERS, Page, SETS, TAB, close, line};
use super::pen;
use super::scan::{Kind, Piece};
use super::sequence::{self, Csi};
use super::snapshot::ALWAYS;

/// The longest address of a link, as other terminals have it.
const ADDRESS: usize = 2083;
/// The longest name of a link.
const NAME: usize = 250;
/// How many bytes of links the cells may hold. Each cell could have another one.
const LINKS: usize = 1024 * 1024;
/// What each link takes besides its text, about.
const LINK: usize = 128;
/// The longest title.
const TITLE: usize = 1024;
/// How many titles a program can put aside.
const TITLES: usize = 10;
/// How many settings of the Kitty keyboard a program can put aside.
const KEYBOARDS: usize = 8;
/// How many modes are remembered that mean nothing here, besides the known ones.
const MODES: usize = 64;

/// Modes that exclude each other: what the mouse reports, and how.
const MOUSE: [u16; 5] = [9, 1000, 1001, 1002, 1003];
const MOUSE_FORM: [u16; 4] = [1005, 1006, 1015, 1016];
/// Scrolling in the second screen with the wheel, which a viewer has to do.
const WHEEL: u16 = 1007;

impl Canvas {
    // Single characters and short sequences.

    pub(super) fn control(&mut self, byte: u8) {
        self.last = None;
        let (row, column) = self.place();
        match byte {
            0x08 => self.go(row, column.saturating_sub(1)),
            b'\t' => self.tab(1),
            b'\n' | 0x0b | 0x0c => {
                self.down(false);
                if self.newline {
                    self.carriage_return();
                }
            }
            b'\r' => self.carriage_return(),
            0x0e => self.shift = CharsetIndex::G1,
            0x0f => self.shift = CharsetIndex::G0,
            _ => {}
        }
    }

    fn carriage_return(&mut self) {
        let (row, _) = self.place();
        self.go(row, 0);
    }

    fn tab(&mut self, count: usize) {
        let (row, mut column) = self.place();
        let last = self.columns() - 1;
        if column == last {
            return;
        }
        for _ in 0..count {
            column = (column + 1..last)
                .find(|&column| self.tabs[column])
                .unwrap_or(last);
            if column == last {
                break;
            }
        }
        self.go(row, column);
    }

    fn tab_back(&mut self, count: usize) {
        let (row, mut column) = self.place();
        for _ in 0..count {
            column = (0..column)
                .rev()
                .find(|&column| self.tabs[column])
                .unwrap_or(0);
            if column == 0 {
                break;
            }
        }
        self.go(row, column);
    }

    /// The next piece of output.
    pub(super) fn take(&mut self, piece: &Piece<'_>) {
        match *piece {
            Piece::Plain(text) => self.print(text),
            Piece::Whole(kind, raw) => match sequence::apart(kind, raw) {
                Some((controls, rest)) => {
                    controls.iter().for_each(|&byte| self.control(byte));
                    self.sequence(kind, &rest);
                }
                None => self.sequence(kind, raw),
            },
            Piece::Broken(kind, raw) => {
                let apart = kind.and_then(|kind| sequence::apart(kind, raw));
                let (controls, _) = apart.unwrap_or_default();
                controls.iter().for_each(|&byte| self.control(byte));
                self.last = None;
            }
            // Images and the like. Nothing of them is kept.
            Piece::Begin(..) | Piece::More(_) | Piece::End(_) => self.last = None,
        }
    }

    fn sequence(&mut self, kind: Kind, raw: &[u8]) {
        match kind {
            Kind::Csi => {
                let csi = Csi::read(raw);
                if csi.sound {
                    self.csi(&csi);
                }
            }
            Kind::Escape => {
                // The one character that stands for `ESC Z` is a question, and not for here.
                let mut between = raw
                    .iter()
                    .skip(1)
                    .filter(|byte| (b' '..=b'/').contains(byte));
                let first = between.next().copied().unwrap_or(0);
                if let (Some(&last @ 0x30..0x7f), None) = (raw.last(), between.next()) {
                    self.escape(first, last);
                }
            }
            Kind::Osc => self.osc(sequence::text(raw).0),
            _ => {}
        }
        // But for the repetition itself, which can be repeated.
        if kind != Kind::Csi || raw.last() != Some(&b'b') {
            self.last = None;
        }
    }

    pub(super) fn escape(&mut self, between: u8, last: u8) {
        match (between, last) {
            (0, b'7') => self.save(),
            (0, b'8') => self.restore(),
            (0, b'D') => self.down(false),
            (0, b'E') => {
                self.down(false);
                self.carriage_return();
            }
            (0, b'H') => {
                let (_, column) = self.place();
                self.tabs[column] = true;
                self.tabs_changed = true;
            }
            (0, b'M') => self.up(),
            (0, b'c') => self.reset(),
            (0, b'n') => self.shift = CharsetIndex::G2,
            (0, b'o') => self.shift = CharsetIndex::G3,
            (0, b'=') => self.keypad = true,
            (0, b'>') => self.keypad = false,
            (b'(' | b')' | b'*' | b'+', _) => {
                let index = SETS[usize::from(between - b'(')];
                self.page.grid.cursor.charsets[index] = match last {
                    b'0' => StandardCharset::SpecialCharacterAndLineDrawing,
                    _ => StandardCharset::Ascii,
                };
            }
            (b'#', b'8') => {
                let all = Cell {
                    c: 'E',
                    ..Cell::default()
                };
                self.unbind(0);
                for row in 0..self.rows() {
                    self.cells(row)[..].fill(all.clone());
                }
                (self.top, self.bottom) = (0, self.rows());
                self.go(0, 0);
            }
            _ => {}
        }
    }

    fn save(&mut self) {
        let page = &mut self.page;
        page.grid.saved_cursor = page.grid.cursor.clone();
        page.saved_origin = self.origin;
        page.saved_shift = self.shift;
    }

    fn restore(&mut self) {
        let page = &mut self.page;
        page.grid.cursor = page.grid.saved_cursor.clone();
        self.origin = page.saved_origin;
        self.shift = page.saved_shift;
        let (row, column) = self.place();
        if self.origin && !(self.top..self.bottom).contains(&row) {
            self.go(row.clamp(self.top, self.bottom - 1), column);
        }
        self.settle();
    }

    /// The smaller reset, which leaves the text and the cursor where they are.
    fn soft_reset(&mut self) {
        (self.insert, self.origin, self.keypad) = (false, false, false);
        (self.wraps, self.cursor_shown) = (true, true);
        (self.top, self.bottom) = (0, self.rows());
        self.shift = CharsetIndex::G0;
        self.set_mode(1, false);
        let grid = &mut self.page.grid;
        grid.cursor.template = Cell::default();
        grid.cursor.charsets = Default::default();
        grid.saved_cursor = Cursor::default();
        (self.page.saved_origin, self.page.saved_shift) = (false, CharsetIndex::G0);
    }

    // Sequences with numbers.

    fn csi(&mut self, csi: &Csi) {
        let (row, column) = self.place();
        let (rows, columns) = (self.rows(), self.columns());
        let count = csi.count_at(0);
        match (csi.mark, csi.between[0], csi.last) {
            (0, 0, b'@') => self.insert_cells(row, column, count),
            (0, 0, b'A') => {
                let first = if row >= self.top { self.top } else { 0 };
                self.go(row.saturating_sub(count).max(first), column);
            }
            (0, 0, b'B' | b'e') => self.go(self.lower(row, count), column),
            (0, 0, b'C' | b'a') => self.go(row, column + count),
            (0, 0, b'D') => self.go(row, column.saturating_sub(count)),
            (0, 0, b'E') => self.go(self.lower(row, count), 0),
            (0, 0, b'F') => {
                let first = if row >= self.top { self.top } else { 0 };
                self.go(row.saturating_sub(count).max(first), 0);
            }
            (0, 0, b'G' | b'`') => self.go(row, count - 1),
            (0, 0, b'd') => self.go_counted(count - 1, column),
            (0, 0, b'H' | b'f') => self.go_counted(count - 1, csi.count_at(1) - 1),
            (0, 0, b'I') => self.tab(count.min(columns)),
            (0, 0, b'Z') => self.tab_back(count.min(columns)),
            (0 | b'?', 0, b'J') => match csi.number(0) {
                0 => {
                    self.erase(row, column, columns);
                    self.erase_rows(row + 1, rows);
                }
                1 => {
                    self.erase_rows(0, row);
                    self.erase(row, 0, column + 1);
                }
                2 if self.main.is_some() => self.erase_rows(0, rows),
                2 => self.clear(),
                3 => self.history.clear(),
                _ => {}
            },
            (0 | b'?', 0, b'K') => match csi.number(0) {
                // Behind the last column there is nothing to clear.
                0 if !self.pending() => self.erase(row, column, columns),
                1 => self.erase(row, 0, column + 1),
                2 => self.erase(row, 0, columns),
                _ => {}
            },
            (0, 0, b'X') => self.erase(row, column, (column + count).min(columns)),
            (0, 0, b'P') => self.delete_cells(row, column, count),
            (0, 0, b'L') if (self.top..self.bottom).contains(&row) => {
                self.scroll_down(row, self.bottom, count);
                self.go(row, 0);
            }
            (0, 0, b'M') if (self.top..self.bottom).contains(&row) => {
                self.scroll_up(row, self.bottom, count, false, false);
                self.go(row, 0);
            }
            (0, 0, b'S') => {
                self.scroll_up(self.top, self.bottom, count, self.top == 0, false);
                self.settle();
            }
            // With more numbers it is about the mouse.
            (0, 0, b'T') if csi.len() == 1 => {
                self.scroll_down(self.top, self.bottom, count);
                self.settle();
            }
            (0, 0, b'b') => self.repeat(count),
            (0, 0, b'g') => match csi.number(0) {
                0 => {
                    self.tabs[column] = false;
                    self.tabs_changed = true;
                }
                3 => {
                    self.tabs.fill(false);
                    (self.tabs_changed, self.tabs_cleared) = (true, true);
                }
                _ => {}
            },
            (b'?', 0, b'W') if csi.number(0) == 5 => {
                self.tabs = (0..columns).map(|column| column % TAB == 0).collect();
                (self.tabs_changed, self.tabs_cleared) = (true, false);
            }
            (0, 0, b'm') => {
                let pen = self.pen();
                pen::apply(pen, csi);
            }
            (0, 0, b'r') => {
                let bottom = match csi.number(1) {
                    0 => rows,
                    bottom => usize::from(bottom).min(rows),
                };
                // At least two rows, as the terminals have it that this comes from.
                if count < bottom {
                    (self.top, self.bottom) = (count - 1, bottom);
                    self.go_counted(0, 0);
                }
            }
            // With numbers it would set margins at the sides, which hardly any terminal has.
            (0, 0, b's') if csi.len() == 1 && csi.number(0) == 0 => self.save(),
            (0, 0, b'u') => self.restore(),
            (0, 0, b'h' | b'l') => {
                for group in csi.groups() {
                    match group[0] {
                        4 => self.insert = csi.last == b'h',
                        20 => self.newline = csi.last == b'h',
                        _ => {}
                    }
                }
            }
            (b'?', 0, b'h' | b'l') => {
                for group in csi.groups() {
                    self.set_mode(group[0], csi.last == b'h');
                }
            }
            (0, 0, b't') => self.window(csi),
            (0, b'!', b'p') => self.soft_reset(),
            (0, b' ', b'q') if csi.number(0) <= 6 => self.cursor_style = Some(csi.number(0)),
            (b'>', 0, b'm') if csi.number(0) == 4 => self.other_keys = Some(csi.number(1).min(3)),
            (b'>', 0, b'n') if csi.number(0) == 4 => self.other_keys = Some(0),
            (b'=' | b'>' | b'<', 0, b'u') => self.keyboard(csi),
            _ => {}
        }
    }

    fn lower(&self, row: usize, count: usize) -> usize {
        let end = if row < self.bottom {
            self.bottom
        } else {
            self.rows()
        };
        (row + count).min(end - 1)
    }

    /// Prints the last character again. Once the screen is full of it, more of them change only the
    /// column where the cursor ends, and that is the same after each whole row.
    fn repeat(&mut self, count: usize) {
        let Some(c) = self.last else {
            return;
        };
        let cells = self.columns() * self.rows();
        let row = self.columns() / self.ruler.width(c).max(1);
        let count = match count.checked_sub(cells) {
            Some(more) => cells + more % row,
            None => count,
        };
        if let Ok(byte) = u8::try_from(c)
            && byte.is_ascii()
        {
            let some = [byte; 256];
            for part in (0..count).step_by(some.len()) {
                self.print_ascii(&some[..some.len().min(count - part)]);
            }
        } else {
            for _ in 0..count {
                self.put(c);
            }
        }
    }

    fn set_mode(&mut self, mode: u16, on: bool) {
        match mode {
            6 => {
                self.origin = on;
                self.go_counted(0, 0);
            }
            7 => self.wraps = on,
            25 => self.cursor_shown = on,
            66 => self.keypad = on,
            47 | 1047 => {
                if on {
                    self.show_second();
                } else {
                    self.show_main();
                    self.settle();
                }
            }
            1048 if on => self.save(),
            1048 => self.restore(),
            1049 if on => {
                if self.main.is_none() {
                    self.save();
                    self.show_second();
                }
            }
            1049 => {
                if self.main.is_some() {
                    self.show_main();
                    self.restore();
                }
            }
            // The first would make another kind of terminal of it, the second change its size, the
            // third allow margins at the sides. The others end by themselves, or the holder takes
            // them out of the stream. The last is what every greater number becomes.
            2 | 3 | 69 | 2026 | 2033 | 2048 | 5522 | 9001 | u16::MAX => {}
            _ => {
                if on {
                    for group in [&MOUSE[..], &MOUSE_FORM[..]] {
                        if group.contains(&mode) {
                            for other in group {
                                if let Some(other) = self.modes.get_mut(other) {
                                    *other = false;
                                }
                            }
                        }
                    }
                }
                if is_known(mode) || self.modes.contains_key(&mode) || self.room_for_mode() {
                    self.modes.insert(mode, on);
                }
            }
        }
    }

    /// Whether one more mode that means nothing here can be remembered. One that is off makes room
    /// for it, as it is in a new terminal.
    fn room_for_mode(&mut self) -> bool {
        let others = || self.modes.iter().filter(|(mode, _)| !is_known(**mode));
        if others().count() < MODES {
            return true;
        }
        let off = others().find(|(_, on)| !**on).map(|(mode, _)| *mode);
        off.is_some_and(|mode| self.modes.remove(&mode).is_some())
    }

    /// Changes to the second screen, which is always empty at first. The cursor stays where it is.
    fn show_second(&mut self) {
        if self.main.is_some() {
            return;
        }
        let (columns, rows) = (self.columns(), self.rows());
        let new = || Page::new(columns, rows);
        let mut page = self.spare.take().unwrap_or_else(new);
        page.grid.cursor = self.page.grid.cursor.clone();
        let mut main = std::mem::replace(&mut self.page, page);
        // As for the cursor that is shown.
        let saved = &main.grid.saved_cursor;
        if saved.input_needs_wrap {
            let row = saved.point.line;
            close(&mut main.grid[row]);
        }
        self.main = Some(main);
        self.erase_rows(0, self.rows());
    }

    pub(super) fn show_main(&mut self) {
        if let Some(main) = self.main.take() {
            let mut second = std::mem::replace(&mut self.page, main);
            self.page.grid.cursor = second.grid.cursor.clone();
            second.clear();
            self.spare = Some(second);
        }
    }

    fn window(&mut self, csi: &Csi) {
        // 1 is the name of the icon alone.
        match (csi.number(0), csi.number(1)) {
            (22, 0 | 2) => {
                if self.titles.len() == TITLES {
                    self.titles.remove(0);
                }
                self.titles.push(self.title.clone());
            }
            (23, 0 | 2) => {
                if let Some(title) = self.titles.pop() {
                    // A viewer keeps its title until it gets another one.
                    self.title = title.or(self.title.take().map(|_| String::new()));
                }
            }
            _ => {}
        }
    }

    fn keyboard(&mut self, csi: &Csi) {
        self.kitty = true;
        let flags = (csi.number(0) & 0x1f) as u8;
        let all = &mut self.page.keyboards;
        match csi.mark {
            b'>' => {
                if all.len() > KEYBOARDS {
                    all.remove(0);
                }
                all.push(flags);
            }
            b'<' => {
                all.truncate(all.len().saturating_sub(csi.count_at(0)));
                if all.is_empty() {
                    all.push(0);
                }
            }
            _ => {
                if let Some(now) = all.last_mut() {
                    *now = match csi.number(1) {
                        2 => *now | flags,
                        3 => *now & !flags,
                        _ => flags,
                    };
                }
            }
        }
    }

    // Sequences with a text.

    fn osc(&mut self, text: &[u8]) {
        let (number, rest) = sequence::first_part(text);
        let Some(number) = sequence::decimal(number) else {
            return;
        };
        match (number, rest) {
            (0 | 2, Some(title)) => {
                let title = legion_wire::clean(&String::from_utf8_lossy(title));
                self.title = Some(title[..title.floor_char_boundary(TITLE)].to_string());
            }
            (4, Some(rest)) => {
                let mut parts = rest.split(|&byte| byte == b';');
                while let (Some(index), Some(color)) = (parts.next(), parts.next()) {
                    if let Some(index) = palette_index(index) {
                        self.recolor(index, sequence::color(color));
                    }
                }
            }
            (8, Some(rest)) => self.link(rest),
            (10..=19, Some(rest)) => {
                for (number, color) in (number..=19).zip(rest.split(|&byte| byte == b';')) {
                    self.recolor(OTHERS + number as u16, sequence::color(color));
                }
            }
            (104, None | Some(b"")) => {
                self.recolored = true;
                self.colors.retain(|&index, _| index >= OTHERS);
            }
            (104, Some(rest)) => {
                self.recolored = true;
                for index in rest.split(|&byte| byte == b';') {
                    if let Some(index) = palette_index(index) {
                        self.colors.remove(&index);
                    }
                }
            }
            (110..=119, _) => {
                self.recolored = true;
                self.colors.remove(&(OTHERS + number as u16 - 100));
            }
            _ => {}
        }
    }

    fn recolor(&mut self, index: u16, color: Option<[u8; 3]>) {
        if let Some(color) = color {
            self.recolored = true;
            self.colors.insert(index, color);
        }
    }

    /// From now on, text is a link, or no longer one.
    fn link(&mut self, text: &[u8]) {
        let (settings, address) = sequence::first_part(text);
        let address = address.unwrap_or_default();
        let name = settings
            .split(|&byte| byte == b':')
            .find_map(|setting| setting.strip_prefix(b"id="))
            .unwrap_or_default();
        let sound = |text: &[u8]| -> Option<String> {
            let text = std::str::from_utf8(text).ok()?;
            (!text.chars().any(char::is_control)).then(|| text.to_string())
        };
        let link = match (sound(name), sound(address)) {
            (Some(name), Some(address))
                if !address.is_empty()
                    && name.len() <= NAME
                    && address.len() <= ADDRESS
                    && self.room_for(name.len() + address.len()) =>
            {
                Some(Hyperlink::new(Some(name), address))
            }
            _ => None,
        };
        self.pen().set_hyperlink(link);
    }

    /// Whether there is room for another link. Which of them still are on a screen takes a look at
    /// every cell, and so happens only after many of them.
    fn room_for(&mut self, length: usize) -> bool {
        let length = length + LINK;
        self.links.bytes += length;
        self.links.since += length;
        if self.links.bytes > LINKS && self.links.since > LINKS / 4 {
            let mut bytes = length;
            for page in std::iter::once(&self.page).chain(&self.main) {
                let mut before = None;
                for row in 0..page.grid.screen_lines() {
                    for cell in page.grid[line(row)].into_iter() {
                        let link = cell.hyperlink();
                        if link.is_some() && link != before {
                            bytes += link.iter().map(length_of).sum::<usize>();
                        }
                        before = link;
                    }
                }
            }
            self.links = Links { bytes, since: 0 };
        }
        self.links.bytes <= LINKS
    }
}

/// Whether a viewer acts on this mode, so that it must never be forgotten.
fn is_known(mode: u16) -> bool {
    mode == WHEEL
        || [&ALWAYS[..], &MOUSE, &MOUSE_FORM]
            .iter()
            .any(|some| some.contains(&mode))
}

fn palette_index(text: &[u8]) -> Option<u16> {
    sequence::decimal(text)
        .filter(|&index| index < 256)
        .map(|index| index as u16)
}

fn length_of(link: &Hyperlink) -> usize {
    link.id().len() + link.uri().len() + LINK
}
