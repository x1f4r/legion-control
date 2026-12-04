//! Containing panics from the pure-Rust picture decoders.
//!
//! The decoders `fs.thumb` uses (`image`, `tiff`, `heic-rs`) are written not to panic, but a file
//! can still reach an assertion or an arithmetic overflow inside them. Left alone, such a panic
//! kills the sandboxed worker with a message naming build and registry paths, which the parent
//! would read as a crash worth retrying. [`guard_decode`] turns it into an ordinary refusal with a
//! fixed message instead: the file is broken, it says so, and it is remembered as undecodable like
//! any other file that cannot be shown.

use std::panic::{AssertUnwindSafe, catch_unwind};

use legion_core::proto::{ErrorBody, ErrorCode};
use serde_json::json;

/// `details.reason` of the error made from a contained decoder panic.
pub(crate) const UNDECODABLE_REASON: &str = "undecodable";

/// Runs one decode, turning a panic inside it into [`undecodable_error`].
///
/// The panic's payload and location are dropped unread: they describe the decoder's source, not
/// the file, and must not reach a caller.
pub(crate) fn guard_decode<T>(
    decode: impl FnOnce() -> Result<T, ErrorBody>,
) -> Result<T, ErrorBody> {
    // `AssertUnwindSafe`: every value the closure touches is either owned by it or dropped by the
    // caller right after an error, so no half-updated state outlives the panic.
    catch_unwind(AssertUnwindSafe(decode)).unwrap_or_else(|_payload| Err(undecodable_error()))
}

/// The refusal for a file whose picture data made a decoder give up mid-way.
///
/// The message is the same for every file and names no path, because nothing in it comes from
/// the decoder that failed.
pub(crate) fn undecodable_error() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        "The picture could not be decoded because its data is malformed.",
    )
    .with_hint("The file may be corrupted; open or download the original instead.")
    .with_details(json!({ "reason": UNDECODABLE_REASON }))
}

/// True when `err` is [`undecodable_error`], which the caller remembers as a bad file.
pub(crate) fn is_undecodable(err: &ErrorBody) -> bool {
    err.details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some(UNDECODABLE_REASON)
}

/// Stops the default panic hook from writing to stderr in this process.
///
/// Only the thumbnail worker calls this, first thing: a panic it cannot contain still ends the
/// process (with status 101), but no message about the decoder's source reaches the parent.
pub(crate) fn silence_panic_messages() {
    std::panic::set_hook(Box::new(|_| {}));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn a_panicking_decode_becomes_a_clean_undecodable_error() {
        let err = guard_decode::<u32>(|| panic!("index out of bounds at src/decoder/image.rs:919"))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed);
        assert!(is_undecodable(&err));
        let text = serde_json::to_string(&err).unwrap();
        for leak in ["panicked", "image.rs", "src/", "919"] {
            assert!(!text.contains(leak), "{leak} leaked into {text}");
        }
    }

    #[test]
    fn results_and_errors_pass_through_unchanged() {
        assert_eq!(guard_decode(|| Ok::<_, ErrorBody>(7)).unwrap(), 7);
        let refused = ErrorBody::new(ErrorCode::Unsupported, "nope");
        let err = guard_decode::<u32>(|| Err(refused.clone())).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert!(!is_undecodable(&err));
    }
}
