//! What `legion sign` does besides asking a person: collect what was asked on all machines, and hand
//! the new list out. Kept apart from the terminal, so that tests can do the same.
//!
//! Only the seam.

use legion_core::PeerBook;
use legion_proto::ErrorBody;
use legion_wire::not_yet;
use legion_wire::peers::{Block, Request, SignedList};

use crate::pool::Fleet;

/// What the machines of the fleet answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Round {
    /// The highest list that any of them has, and `None` if there is no fleet yet.
    pub list: Option<SignedList>,
    /// What was asked and is not answered by that list, each with the machine it was reported by.
    pub open: Vec<Request>,
    /// Whom they block without a signature.
    pub blocked: Vec<Block>,
    /// The machines that did not answer.
    pub silent: Vec<String>,
}

/// Asks every machine of the fleet for its list, its blocks and its open requests. Nothing is asked
/// yet.
pub async fn collect(fleet: &Fleet, book: &PeerBook) -> Result<Round, ErrorBody> {
    let _ = (fleet, book);
    Err(not_yet("collect what was asked on other machines"))
}

/// Gives a signed list to every machine of the fleet, and to those of it that are new, and says for
/// each whether it has taken it. With `new_fleet`, they leave the fleet they are in for the one of
/// this list. It reaches no machine yet.
pub async fn hand_out(
    fleet: &Fleet,
    signed: &SignedList,
    new_fleet: bool,
) -> Vec<(String, Result<(), ErrorBody>)> {
    let _ = (fleet, signed, new_fleet);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use legion_core::Paths;
    use legion_proto::ErrorCode;

    use super::*;

    #[tokio::test]
    async fn a_round_that_asks_nobody_is_an_error_and_not_an_empty_answer() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let round = collect(&Fleet::new(&paths), &PeerBook::open(&paths)).await;
        assert_eq!(round.unwrap_err().code, ErrorCode::Unsupported);
    }
}
