//! The relay's own way onto the mesh, over which machines bring it their lists.
//!
//! Only the seam: nobody can bring one yet.
#![cfg_attr(not(test), expect(dead_code, reason = "no relay runs yet"))]

use legion_core::CancellationToken;
use legion_proto::ErrorBody;
use legion_wire::not_yet;

use crate::keys::RelayKeys;

/// Takes lists for `state` until `stop` is cancelled.
pub(crate) async fn listen(state: RelayKeys, stop: CancellationToken) -> Result<(), ErrorBody> {
    let _ = (state, stop);
    Err(not_yet("run a relay"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn says_that_it_takes_no_list() {
        let error = listen(RelayKeys::new(), CancellationToken::new()).await;
        assert!(error.unwrap_err().message.contains("relay"));
    }
}
