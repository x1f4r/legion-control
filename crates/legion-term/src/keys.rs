//! Names of keys, as an agent writes them, and what a terminal sends for them.

use legion_proto::ErrorBody;
use legion_wire::not_yet;

/// The bytes for these keys: `Enter`, `Up`, `C-c`, `F5`, or a single character.
pub fn encode(names: &[String]) -> Result<Vec<u8>, ErrorBody> {
    let _ = names;
    Err(not_yet("send keys by their names"))
}
