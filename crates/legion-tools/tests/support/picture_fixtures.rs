//! The picture fixtures of the `fs.thumb` tests: those `legion-testkit` builds, and the small HEIC
//! and hostile files committed in `tests/fixtures/pictures` (see the README there for how they
//! were made).

#![allow(clippy::panic)]

pub use legion_testkit::pictures::*;

/// Reads one committed fixture.
pub fn fixture(name: &str) -> Vec<u8> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pictures");
    std::fs::read(dir.join(name)).unwrap_or_else(|err| panic!("fixture {name}: {err}"))
}
