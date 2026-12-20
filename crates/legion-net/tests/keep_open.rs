//! A separate binary so the CI scheduler can run this deadline without competing disk tests.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::{self, BufRead};
use std::time::{Duration, Instant};

use legion_core::{CancellationToken, Door, Paths};
use legion_net::stream::{Host, STREAM_PROTOCOL, StreamServeOptions, serve_with_options};
use serde_json::{Value, json};

fn read_frame_line(input: &mut &[u8]) -> Value {
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn keep_open_gets_do_not_wait_for_watchdog_polls_between_frames() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_explicit_home(dir.path()).unwrap();
    fs::create_dir_all(paths.config_dir()).unwrap();
    fs::create_dir_all(paths.state_dir()).unwrap();
    let data_file = dir.path().join("sample.bin");
    fs::write(&data_file, [0xABu8; 4096]).unwrap();

    fs::write(
        paths.config_file("policy.toml"),
        format!(
            "default = \"owner\"\n\n[principals.reader]\nrole = \"ro\"\n\n[roles.ro]\nallow = [\"effect:read\"]\npaths = [{:?}]\n",
            dir.path().to_string_lossy()
        ),
    )
    .unwrap();

    let host = Host::new(paths, "tower");
    let mut request = json!({
        "protocol": STREAM_PROTOCOL,
        "op": "get",
        "path": data_file,
        "offset": 0,
        "length": 1024,
        "keep_open": true,
    })
    .to_string();
    request.push('\n');
    let keep_abort = CancellationToken::new();
    let opts = StreamServeOptions {
        abort_on_revoke: Some(keep_abort.clone()),
        ..StreamServeOptions::default()
    };
    let input = io::Cursor::new(request.repeat(30).into_bytes());
    let mut out = Vec::new();
    let batch_started = Instant::now();
    serve_with_options(
        &host,
        Some("reader"),
        Door::Stream,
        None,
        opts,
        input,
        &mut out,
    )
    .unwrap();
    assert!(
        batch_started.elapsed() < Duration::from_secs(1),
        "30 keep_open gets with watchdog took {:?} (expected well under 1s)",
        batch_started.elapsed()
    );
    assert!(!keep_abort.is_cancelled());

    // A fast rejection or a truncated stream must never count as a fast read.
    let mut frames = out.as_slice();
    assert_eq!(read_frame_line(&mut frames)["protocol"], STREAM_PROTOCOL);
    for _ in 0..30 {
        let header = read_frame_line(&mut frames);
        assert_eq!(header["keep_open"], true);
        assert_eq!(header["length"], 1024);
        let (payload, rest) = frames.split_at(1024);
        assert_eq!(payload, &[0xAB; 1024]);
        frames = rest;
        assert_eq!(read_frame_line(&mut frames), json!({"done": true}));
    }
    assert!(frames.is_empty());
}
