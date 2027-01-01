//! Questions of a program to its terminal, such as where the cursor stands. The holder answers them
//! itself, so that each is answered once, however many look.
//!
//! Only the seam: every byte passes, and nothing is answered.

use legion_wire::hold::Colors;

use crate::screen::Screen;

/// Takes the questions out of the output of a program.
#[derive(Debug)]
pub struct Filter {
    colors: Option<Colors>,
}

impl Filter {
    /// A filter for a terminal with these colours, or the usual ones.
    pub fn new(colors: Option<Colors>) -> Filter {
        Filter { colors }
    }

    /// The colours it answers with.
    pub fn colors(&self) -> Option<Colors> {
        self.colors
    }

    /// Passes output on to `out` without the questions in it, and puts the answers, which are input
    /// of the program, into `answers`. A question may be cut anywhere between two calls.
    pub fn pass(
        &mut self,
        bytes: &[u8],
        screen: &Screen,
        out: &mut Vec<u8>,
        answers: &mut Vec<u8>,
    ) {
        let _ = (screen, answers);
        out.extend_from_slice(bytes);
    }
}
