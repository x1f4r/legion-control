//! The screen of a terminal as its program has painted it, kept so that it can be painted again for
//! whoever looks later.
//!
//! Only the seam: this screen stays empty.

/// A screen and the lines that have left it at the top.
#[derive(Debug)]
pub struct Screen {
    cols: u16,
    rows: u16,
}

impl Screen {
    /// An empty screen of this size that keeps about `scrollback_bytes` of lines above it.
    pub fn new(cols: u16, rows: u16, scrollback_bytes: usize) -> Screen {
        let _ = scrollback_bytes;
        Screen { cols, rows }
    }

    /// Takes output of the program. A sequence may be cut anywhere between two calls.
    pub fn feed(&mut self, bytes: &[u8]) {
        let _ = bytes;
    }

    /// Changes the size.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        (self.cols, self.rows) = (cols, rows);
    }

    /// Its size: columns and rows.
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Bytes that make an empty terminal of the same size look like this one, with up to `history`
    /// lines above the screen.
    pub fn snapshot(&self, history: u32) -> Vec<u8> {
        let _ = history;
        Vec::new()
    }

    /// What can be read on it, without colours, with up to `history` lines above the screen.
    pub fn text(&self, history: u32) -> String {
        let _ = history;
        String::new()
    }

    /// The title the program gave its window.
    pub fn title(&self) -> &str {
        ""
    }

    /// Whether the program shows its second screen, as editors do.
    pub fn alt(&self) -> bool {
        false
    }

    /// Where the cursor stands: column and row, both from 0.
    pub fn cursor(&self) -> (u16, u16) {
        (0, 0)
    }
}
