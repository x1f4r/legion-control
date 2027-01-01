//! Three-role relayed `legion stream` test bed:
//! - Role 1: device (only talks to `tower`, has no direct entry for `studio`)
//! - Role 2: `tower` (paired relay node with `studio` in its `fleet.toml`)
//! - Role 3: `studio` (target node holding the files and path grants)
//!
//! Uses the built `legion` binary over the `command` connector (and self-executes as a helper for
//! slow streams, heartbeats, old relays without `relay`/`stream.relay`, and mid-transfer kills).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use common::{Home, PATIENCE};
use serde_json::{Value, json};

const LEGION_BIN: &str = env!("CARGO_BIN_EXE_legion");
const HELPER_FLAG: &str = "--relay-helper";

/// How far apart the messages of the paced targets come.
const PACED_BY: Duration = Duration::from_millis(500);

/// How soon something must end by itself, where the timeout that would end it otherwise is at least
/// 60 s away. It takes a few seconds at most; the rest is for a loaded machine.
const PROMPTLY: Duration = Duration::from_secs(20);

/// One wait between two looks at whether a revoked stream has ended.
const REVOKED_POLL: Duration = Duration::from_millis(50);
/// How many of them it may live on: 6 s, where the program allows itself 3 s. Counted in waits and
/// not in time, because a busy machine delays the program and these waits alike.
const REVOKED_POLLS: u32 = 120;

type Test = (&'static str, fn());

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(HELPER_FLAG) {
        return helper(&args[1..]);
    }
    let tests: &[Test] = &[
        (
            "relayed_get_ranges_keep_open_and_dual_audit",
            relayed_get_ranges_keep_open_and_dual_audit,
        ),
        (
            "relayed_put_cancel_leaves_same_partial_as_direct_and_resumes",
            relayed_put_cancel_leaves_same_partial_as_direct_and_resumes,
        ),
        (
            "relayed_blocks_and_ranges_reach_the_target",
            relayed_blocks_and_ranges_reach_the_target,
        ),
        (
            "what_an_older_relay_or_target_does_not_know_is_refused_and_not_misread",
            what_an_older_relay_or_target_does_not_know_is_refused_and_not_misread,
        ),
        (
            "a_relay_lets_only_a_caller_it_lets_read_put_ranges",
            a_relay_lets_only_a_caller_it_lets_read_put_ranges,
        ),
        (
            "losing_the_right_to_read_ends_a_put_of_ranges_direct_and_relayed",
            losing_the_right_to_read_ends_a_put_of_ranges_direct_and_relayed,
        ),
        (
            "a_cancelled_put_leaves_the_old_file_direct_and_relayed",
            a_cancelled_put_leaves_the_old_file_direct_and_relayed,
        ),
        (
            "a_relay_waits_for_a_target_that_is_busy_between_ranges",
            a_relay_waits_for_a_target_that_is_busy_between_ranges,
        ),
        (
            "relayed_stat_manifest_pack_unpack_delete_and_local_self",
            relayed_stat_manifest_pack_unpack_delete_and_local_self,
        ),
        (
            "refusals_relay_denies_target_denies_path_outside_grant_and_no_escalation",
            refusals_relay_denies_target_denies_path_outside_grant_and_no_escalation,
        ),
        (
            "hops_limit_chained_via_and_old_relay_refusal",
            hops_limit_chained_via_and_old_relay_refusal,
        ),
        (
            "heartbeats_pass_through_and_both_ends_dying_close_in_bounded_time",
            heartbeats_pass_through_and_both_ends_dying_close_in_bounded_time,
        ),
        (
            "stuck_target_50mb_get_sigstop_client_gone_and_timeout",
            stuck_target_50mb_get_sigstop_client_gone_and_timeout,
        ),
        (
            "stuck_target_checksum_stat_sigstop_timeout_and_client_gone",
            stuck_target_checksum_stat_sigstop_timeout_and_client_gone,
        ),
        (
            "heartbeats_and_data_reset_the_deadline_between_messages",
            heartbeats_and_data_reset_the_deadline_between_messages,
        ),
        (
            "a_relay_gives_up_on_a_target_that_is_only_ever_busy",
            a_relay_gives_up_on_a_target_that_is_only_ever_busy,
        ),
        (
            "relay_shutdown_is_labelled_with_relay_machine",
            relay_shutdown_is_labelled_with_relay_machine,
        ),
        (
            "relayed_move_source_removal_is_refused_in_default_build",
            relayed_move_source_removal_is_refused_in_default_build,
        ),
        (
            "relayed_put_if_exists_fail_refuses_existing_file_and_preserves_fields",
            relayed_put_if_exists_fail_refuses_existing_file_and_preserves_fields,
        ),
        (
            "relayed_put_revoked_by_device_deletion_matches_direct",
            relayed_put_revoked_by_device_deletion_matches_direct,
        ),
        (
            "relayed_put_revoked_by_role_narrowing_matches_direct",
            relayed_put_revoked_by_role_narrowing_matches_direct,
        ),
        (
            "relayed_unpack_revoked_by_role_narrowing_matches_direct",
            relayed_unpack_revoked_by_role_narrowing_matches_direct,
        ),
        (
            "relayed_pack_revoked_by_role_narrowing_matches_direct",
            relayed_pack_revoked_by_role_narrowing_matches_direct,
        ),
        (
            "an_unread_list_of_blocks_stops_when_the_right_to_read_goes",
            an_unread_list_of_blocks_stops_when_the_right_to_read_goes,
        ),
        (
            "relayed_stalled_get_revoked_on_relay_stops_both_sides_like_direct",
            relayed_stalled_get_revoked_on_relay_stops_both_sides_like_direct,
        ),
        (
            "relayed_tunnel_over_command_systems_chained_via_hops_and_field_validation",
            relayed_tunnel_over_command_systems_chained_via_hops_and_field_validation,
        ),
        (
            "relayed_tunnel_idle_survives_short_timeout_revocation_and_teardown",
            relayed_tunnel_idle_survives_short_timeout_revocation_and_teardown,
        ),
        (
            "relayed_tunnel_auth_refusals_and_four_tunnel_cap",
            relayed_tunnel_auth_refusals_and_four_tunnel_cap,
        ),
        (
            "tunnel_admission_follows_how_the_session_arrived_not_hops",
            tunnel_admission_follows_how_the_session_arrived_not_hops,
        ),
    ];
    legion_testkit::main(tests, |test| test())
}

fn helper(args: &[String]) -> ExitCode {
    // Exercise a cold target that takes longer to start than the test's idle interval.
    if std::env::var_os("LEGION_TEST_DELAY_TUNNEL_GREETING").is_some() {
        std::thread::sleep(Duration::from_millis(350));
    }
    match args.first().map(String::as_str) {
        Some("node") => {
            // Args: node <legion_home> <user_home> <subcommand>
            let legion_home = &args[1];
            let user_home = &args[2];
            let sub = &args[3];
            let mut cmd = Command::new(LEGION_BIN);
            cmd.arg(sub)
                .env("LEGION_HOME", legion_home)
                .env("HOME", user_home)
                .env("USERPROFILE", user_home)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                let err = cmd.exec();
                panic!("exec legion node failed: {err}");
            }
            #[cfg(not(unix))]
            {
                let status = cmd.status().expect("spawn legion node");
                ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8)
            }
        }
        Some("node-before-blocks") => {
            // Args: node-before-blocks <legion_home> <user_home> <subcommand> [--as <principal>]
            let mut cmd = Command::new(LEGION_BIN);
            cmd.args(&args[3..])
                .env("LEGION_HOME", &args[1])
                .env("HOME", &args[2])
                .env("USERPROFILE", &args[2])
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME");
            common::stream_before_blocks(cmd)
        }
        Some("node-pid") => {
            // Args: node-pid <pid_file> <legion_home> <user_home> <subcommand>
            let pid_file = PathBuf::from(&args[1]);
            let legion_home = &args[2];
            let user_home = &args[3];
            let sub = &args[4];
            fs::write(&pid_file, std::process::id().to_string()).unwrap();
            let mut cmd = Command::new(LEGION_BIN);
            cmd.arg(sub)
                .env("LEGION_HOME", legion_home)
                .env("HOME", user_home)
                .env("USERPROFILE", user_home)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                let err = cmd.exec();
                panic!("exec legion node-pid failed: {err}");
            }
            #[cfg(not(unix))]
            {
                let status = cmd.status().expect("spawn legion node-pid");
                ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8)
            }
        }
        Some("stalling-stat") => {
            // Args: stalling-stat <pid_file> <seen_file> <subcommand>
            let pid_file = PathBuf::from(&args[1]);
            let seen_file = PathBuf::from(&args[2]);
            fs::write(&pid_file, std::process::id().to_string()).unwrap();
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            if stdin.read_line(&mut line).unwrap_or(0) > 0 {
                fs::write(&seen_file, &line).unwrap();
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            ExitCode::SUCCESS
        }
        Some("paced-heartbeat-stat") => {
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            let _ = stdin.read_line(&mut line);
            for _ in 0..3 {
                std::thread::sleep(PACED_BY);
                writeln!(out, "{}", json!({ "busy": true })).unwrap();
                out.flush().unwrap();
            }
            std::thread::sleep(PACED_BY);
            writeln!(out, "{}", json!({ "kind": "file", "size": 456 })).unwrap();
            out.flush().unwrap();
            ExitCode::SUCCESS
        }
        Some("slow-copier") => {
            // Args: slow-copier <whether it says it is busy> <how many bytes it then takes>
            // Takes a put, and copies for longer than the relay waits before it reads any of it.
            let busy = args[1] == "busy";
            let length: u64 = args[2].parse().unwrap();
            let mut out = std::io::stdout().lock();
            let mut say = |line: Value| {
                writeln!(out, "{line}").unwrap();
                out.flush().unwrap();
            };
            say(json!({ "protocol": 1, "capabilities": ["blocks", "stream.relay"] }));
            let mut stdin = BufReader::with_capacity(1024, std::io::stdin());
            stdin.read_line(&mut String::new()).unwrap();
            say(json!({ "offset": 0 }));
            for _ in 0..8 {
                std::thread::sleep(PACED_BY);
                if busy {
                    say(json!({ "busy": true }));
                }
            }
            let taken = std::io::copy(&mut stdin.take(length), &mut std::io::sink()).unwrap();
            say(json!({ "ok": taken == length, "size": length, "hash": "" }));
            ExitCode::SUCCESS
        }
        Some("always-busy") => {
            // Args: always-busy <how many bytes it takes slowly> <whether it then answers>
            // Says that it is busy all the time: for a stat, while it takes a put, and after that.
            let (length, answers) = (args[1].parse::<usize>().unwrap(), args[2] == "answers");
            let mut out = std::io::stdout().lock();
            let mut say = |line: Value| writeln!(out, "{line}").and_then(|()| out.flush());
            say(json!({ "protocol": 1, "capabilities": ["stream.relay"] })).unwrap();
            let mut stdin = BufReader::with_capacity(1024, std::io::stdin());
            let mut header = String::new();
            stdin.read_line(&mut header).unwrap();
            if header.contains("\"put\"") {
                say(json!({ "offset": 0 })).unwrap();
                for _ in 0..16 {
                    std::thread::sleep(Duration::from_millis(200));
                    stdin.read_exact(&mut vec![0; length / 16]).unwrap();
                    say(json!({ "busy": true })).unwrap();
                }
            }
            if answers {
                let _ = say(json!({ "ok": true }));
                return ExitCode::SUCCESS;
            }
            while say(json!({ "busy": true })).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
            ExitCode::SUCCESS
        }
        Some("slow-list") => {
            // Args: slow-list <how long its answer is>
            // Lists blocks in one line, which it takes 3 seconds to write.
            let mut out = std::io::stdout().lock();
            let greeting = json!({ "protocol": 1, "capabilities": ["stream.relay"] });
            writeln!(out, "{greeting}").unwrap();
            out.flush().unwrap();
            std::io::stdin().read_line(&mut String::new()).unwrap();
            let line = json!({ "size": 1, "hashes": "0".repeat(args[1].parse().unwrap()) });
            let line = format!("{line}\n").into_bytes();
            for piece in line.chunks(line.len().div_ceil(10)) {
                std::thread::sleep(Duration::from_millis(300));
                out.write_all(piece).unwrap();
                out.flush().unwrap();
            }
            ExitCode::SUCCESS
        }
        Some("paced-get") => {
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            let _ = stdin.read_line(&mut line);
            let chunk = vec![0x42u8; 16 * 1024];
            let total = (chunk.len() * 3) as u64;
            writeln!(
                out,
                "{}",
                json!({
                    "size": total,
                    "offset": 0,
                    "length": total,
                    "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 }
                })
            )
            .unwrap();
            out.flush().unwrap();
            for _ in 0..3 {
                std::thread::sleep(PACED_BY);
                if out.write_all(&chunk).is_err() || out.flush().is_err() {
                    return ExitCode::from(1);
                }
            }
            ExitCode::SUCCESS
        }
        Some("old-relay") => {
            // Simulates an older `legion stream` that emits `{"protocol": 1}` without
            // `capabilities` and answers `unsupported` for `op: "relay"`.
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", json!({ "protocol": 1 })).unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            if stdin.read_line(&mut line).unwrap_or(0) > 0 {
                let err = json!({
                    "error": {
                        "code": "unsupported",
                        "message": "This node does not know the stream operation relay; it knows manifest, stat, get, put, pack, unpack, delete.",
                        "machine": "oldrelay",
                        "details": { "protocol": [1], "ops": ["manifest", "stat", "get", "put", "pack", "unpack", "delete"] }
                    }
                });
                writeln!(out, "{err}").unwrap();
                out.flush().unwrap();
            }
            ExitCode::from(1)
        }
        Some("heartbeat-stat") => {
            // Emits greeting, reads header, emits two `{"busy": true}` lines, then replies.
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            let _ = stdin.read_line(&mut line);
            writeln!(out, "{}", json!({ "busy": true })).unwrap();
            out.flush().unwrap();
            std::thread::sleep(Duration::from_millis(40));
            writeln!(out, "{}", json!({ "busy": true })).unwrap();
            out.flush().unwrap();
            writeln!(out, "{}", json!({ "kind": "file", "size": 123 })).unwrap();
            out.flush().unwrap();
            ExitCode::SUCCESS
        }
        Some("slow-get") => {
            // Writes a marker file while alive and removes it on exit, emitting a 32 MiB `get`
            // reply in 64 KiB chunks so the client can die mid-get while the test observes both
            // relay and target teardown time.
            struct RemoveOnDrop(PathBuf);
            impl Drop for RemoveOnDrop {
                fn drop(&mut self) {
                    let _ = fs::remove_file(&self.0);
                }
            }
            let pid_file = PathBuf::from(&args[1]);
            fs::write(&pid_file, std::process::id().to_string()).unwrap();
            let _guard = RemoveOnDrop(pid_file);
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            if stdin.read_line(&mut line).unwrap_or(0) == 0 {
                return ExitCode::SUCCESS;
            }
            let total: u64 = 32 * 1024 * 1024;
            writeln!(
                out,
                "{}",
                json!({
                    "size": total,
                    "offset": 0,
                    "length": total,
                    "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 }
                })
            )
            .unwrap();
            out.flush().unwrap();
            let chunk = vec![0x5Au8; 64 * 1024];
            let mut sent = 0u64;
            while sent < total {
                if out.write_all(&chunk).is_err() || out.flush().is_err() {
                    return ExitCode::from(1);
                }
                sent += chunk.len() as u64;
                std::thread::sleep(Duration::from_millis(10));
            }
            ExitCode::SUCCESS
        }
        Some("dying-put") => {
            // Accepts a `put` header, sends `{"offset": 0}`, reads 64 KiB, then aborts immediately
            // (simulating target process killed mid-put).
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({ "protocol": 1, "capabilities": ["stream.relay"] })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            if stdin.read_line(&mut line).unwrap_or(0) == 0 {
                return ExitCode::from(1);
            }
            writeln!(out, "{}", json!({ "offset": 0 })).unwrap();
            out.flush().unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let _ = stdin.read_exact(&mut buf);
            std::process::exit(9);
        }
        Some("echo-put-header") => {
            // Records the exact stream header line received from the relay and refuses with
            // `exists` when `if_exists == "fail"`.
            let seen_file = PathBuf::from(&args[1]);
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({
                    "protocol": 1,
                    "capabilities": ["if_exists", "stream.relay"]
                })
            )
            .unwrap();
            out.flush().unwrap();
            let mut line = String::new();
            let mut stdin = BufReader::new(std::io::stdin());
            if stdin.read_line(&mut line).unwrap_or(0) == 0 {
                return ExitCode::from(1);
            }
            fs::write(&seen_file, &line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if req.get("if_exists").and_then(Value::as_str) == Some("fail") {
                let err = json!({
                    "error": {
                        "code": "exists",
                        "message": "Target file already exists.",
                        "machine": "echoput"
                    }
                });
                writeln!(out, "{err}").unwrap();
                out.flush().unwrap();
                return ExitCode::from(1);
            }
            writeln!(out, "{}", json!({ "offset": 0 })).unwrap();
            out.flush().unwrap();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown relay helper mode: {other:?}");
            ExitCode::from(2)
        }
    }
}

fn self_exe() -> String {
    std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn node(name: &str) -> Home {
    let home = Home::new();
    home.write_config("node.toml", &format!("name = \"{name}\"\n"));
    home
}

fn legion_home_of(home: &Home) -> PathBuf {
    home.state().parent().unwrap().to_path_buf()
}

fn write_home_file(home: &Home, rel: &str, bytes: &[u8]) {
    let path = home.home().join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, bytes).unwrap();
}

fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn fleet_entry_for_node(alias: &str, target: &Home) -> String {
    let exe = toml_string(&self_exe());
    let flag = toml_string(HELPER_FLAG);
    let mode = toml_string("node");
    let lh = toml_string(&legion_home_of(target).to_string_lossy());
    let uh = toml_string(&target.home().to_string_lossy());
    format!("[machines.{alias}]\ncommand = [{exe}, {flag}, {mode}, {lh}, {uh}, \"rpc\"]\n")
}

fn fleet_entry_for_helper(alias: &str, mode: &str, extra: &[&str]) -> String {
    let mut argv = vec![
        toml_string(&self_exe()),
        toml_string(HELPER_FLAG),
        toml_string(mode),
    ];
    for item in extra {
        argv.push(toml_string(item));
    }
    argv.push(toml_string("rpc"));
    format!("[machines.{alias}]\ncommand = [{}]\n", argv.join(", "))
}

fn spawn_stream(node_home: &Home, pinned: Option<&str>) -> Child {
    spawn_stream_with_timeout(node_home, pinned, None)
}

fn spawn_stream_with_timeout(
    node_home: &Home,
    pinned: Option<&str>,
    relay_timeout_ms: Option<u64>,
) -> Child {
    let mut cmd = Command::new(LEGION_BIN);
    cmd.arg("stream");
    if let Some(p) = pinned {
        cmd.arg("--as").arg(p);
    }
    cmd.env("LEGION_HOME", legion_home_of(node_home))
        .env("HOME", node_home.home())
        .env("USERPROFILE", node_home.home())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME");
    if let Some(ms) = relay_timeout_ms {
        cmd.env("LEGION_TEST_RELAY_TIMEOUT_MS", ms.to_string());
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn legion stream")
}

#[cfg(unix)]
fn fleet_entry_for_node_with_pid(alias: &str, pid_file: &std::path::Path, target: &Home) -> String {
    let exe = toml_string(&self_exe());
    let flag = toml_string(HELPER_FLAG);
    let mode = toml_string("node-pid");
    let pf = toml_string(&pid_file.to_string_lossy());
    let lh = toml_string(&legion_home_of(target).to_string_lossy());
    let uh = toml_string(&target.home().to_string_lossy());
    format!("[machines.{alias}]\ncommand = [{exe}, {flag}, {mode}, {pf}, {lh}, {uh}, \"rpc\"]\n")
}

fn read_json_line<R: BufRead>(reader: &mut R) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read json line");
    assert!(n > 0, "unexpected EOF waiting for JSON line");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON line {line:?}: {e}"))
}

/// The next line that says more than that the node is at work.
fn read_answer<R: BufRead>(reader: &mut R) -> Value {
    loop {
        let line = read_json_line(reader);
        if line != json!({ "busy": true }) {
            return line;
        }
    }
}

fn read_greeting<R: BufRead>(reader: &mut R) -> Value {
    let g = read_json_line(reader);
    assert_eq!(g["protocol"], json!(1), "bad greeting: {g}");
    assert!(
        g["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|v| v == "stream.relay")),
        "greeting missing stream.relay: {g}"
    );
    g
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) {
    writeln!(writer, "{value}").unwrap();
    writer.flush().unwrap();
}

fn audit_entries(home: &Home) -> Vec<Value> {
    let path = home.state().join("audit.jsonl");
    if !path.is_file() {
        return Vec::new();
    }
    fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn write_device_policy(home: &Home, role_body: &str) {
    home.write_config(
        "policy.toml",
        &format!(
            r#"
[principals.device]
role = "device_role"

[roles.device_role]
{role_body}
"#
        ),
    );
}

fn relayed_get_ranges_keep_open_and_dual_audit() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_device_policy(&tower, "allow = [\"fs.read\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\"]\n");

    let media: Vec<u8> = (0..200_000usize).map(|i| (i % 251) as u8).collect();
    write_home_file(&studio, "media/clip.bin", &media);

    // 1. Single ranged get through relay `tower` targeting `studio`.
    let mut child = spawn_stream(&tower, Some("device"));
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);

    write_json_line(
        &mut stdin,
        &json!({
            "protocol": 1,
            "op": "relay",
            "on": "studio",
            "request": {
                "protocol": 1,
                "op": "get",
                "path": "~/media/clip.bin",
                "offset": 1234,
                "length": 5000
            }
        }),
    );
    drop(stdin);

    let ready = read_json_line(&mut stdout);
    assert_eq!(ready["size"], json!(media.len()));
    assert_eq!(ready["offset"], json!(1234));
    assert_eq!(ready["length"], json!(5000));
    let mut got = vec![0u8; 5000];
    stdout.read_exact(&mut got).unwrap();
    assert_eq!(got, &media[1234..6234]);
    assert!(child.wait().unwrap().success());

    // 2. Persistent `keep_open: true` multi-window get through relay `tower` -> `studio`.
    let mut child = spawn_stream(&tower, Some("device"));
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);

    for (offset, len) in [(0u64, 4096u64), (10_000, 8192), (190_000, 20_000)] {
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "get",
                    "path": "~/media/clip.bin",
                    "offset": offset,
                    "length": len,
                    "keep_open": true
                }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["keep_open"], json!(true));
        let expected_len = ready["length"].as_u64().unwrap() as usize;
        let mut chunk = vec![0u8; expected_len];
        stdout.read_exact(&mut chunk).unwrap();
        assert_eq!(
            chunk,
            &media[offset as usize..offset as usize + expected_len]
        );
        let done = read_json_line(&mut stdout);
        assert_eq!(done, json!({ "done": true }));
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Verify audit logs on BOTH nodes (relay records `target: "studio"`, target records `studio`).
    let tower_audit = audit_entries(&tower);
    assert!(
        tower_audit.iter().any(|e| {
            e["target"] == "studio"
                && e["tool"] == "stream.get"
                && e["principal"] == "device"
                && e["outcome"] == "ok"
        }),
        "tower audit missing relayed stream.get targeting studio: {tower_audit:?}"
    );
    let studio_audit = audit_entries(&studio);
    assert!(
        studio_audit.iter().any(|e| {
            e["target"] == "studio"
                && e["tool"] == "stream.get"
                && e["principal"] == "device"
                && e["outcome"] == "ok"
        }),
        "studio audit missing stream.get for device: {studio_audit:?}"
    );
}

fn relayed_put_cancel_leaves_same_partial_as_direct_and_resumes() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");

    let payload: Vec<u8> = (0..256 * 1024usize)
        .map(|i| b'a' + ((i * 7 + 13) % 26) as u8)
        .collect();
    let digest = legion_core::tokens::hash(std::str::from_utf8(&payload).unwrap());
    let cut = 96 * 1024usize;

    // A) Direct cancelled put on `studio` for baseline comparison.
    {
        let mut child = spawn_stream(&studio, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "put",
                "path": "~/uploads/direct.bin",
                "size": payload.len(),
                "hash": digest,
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["offset"], json!(0));
        stdin.write_all(&payload[..cut]).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let _ = child.wait().unwrap();
    }

    // B) Relayed cancelled put through `tower` targeting `studio`.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/uploads/relayed.bin",
                    "size": payload.len(),
                    "hash": digest,
                }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["offset"], json!(0));
        stdin.write_all(&payload[..cut]).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let _ = child.wait().unwrap();
    }

    let direct_target = studio.home().join("uploads/direct.bin");
    let relayed_target = studio.home().join("uploads/relayed.bin");
    assert!(!direct_target.exists());
    assert!(!relayed_target.exists());
    let direct_part = studio.home().join("uploads/direct.bin.legion-part");
    let relayed_part = studio.home().join("uploads/relayed.bin.legion-part");
    assert!(
        direct_part.is_file(),
        "direct cancel should leave .legion-part"
    );
    assert!(
        relayed_part.is_file(),
        "relayed cancel should leave .legion-part"
    );
    assert_eq!(
        fs::read(&relayed_part).unwrap(),
        fs::read(&direct_part).unwrap(),
        "cancelled relayed put must leave the exact same partial file bytes as cancelled direct put"
    );

    // C) Resume the relayed put from the partial offset and verify final file integrity.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/uploads/relayed.bin",
                    "size": payload.len(),
                    "hash": digest,
                }
            }),
        );
        let ready = read_json_line(&mut stdout);
        let offset = ready["offset"].as_u64().unwrap() as usize;
        assert_eq!(offset, cut);
        stdin.write_all(&payload[offset..]).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let done = read_answer(&mut stdout);
        assert_eq!(done["ok"], json!(true));
        assert_eq!(done["size"], json!(payload.len()));
        assert_eq!(done["hash"], json!(digest));
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(fs::read(&relayed_target).unwrap(), payload);
    assert!(!relayed_part.exists());
}

fn relayed_blocks_and_ranges_reach_the_target() {
    const BLOCK: usize = 64 * 1024;
    let tower = node("tower");
    let studio = node("studio");
    // As long as the list of a file of 1.3 GB, which is longer than any other reply.
    let longest = (20_000 * 64).to_string();
    tower.write_config(
        "fleet.toml",
        &format!(
            "{}{}",
            fleet_entry_for_node("studio", &studio),
            fleet_entry_for_helper("attic", "slow-list", &[&longest])
        ),
    );
    for home in [&tower, &studio] {
        write_device_policy(home, "allow = [\"fs.read\", \"fs.write\"]\n");
    }
    let old = vec![1u8; 3 * BLOCK];
    write_home_file(&studio, "f.bin", &old);

    let ask_within = |limit: Option<u64>, on: &str, request: Value, body: &[u8]| -> Vec<u8> {
        let mut child = spawn_stream_with_timeout(&tower, Some("device"), limit);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({"protocol": 1, "op": "relay", "on": on, "request": request}),
        );
        stdin.write_all(body).unwrap();
        // The input stays open: the relay must know by itself how much of it there is.
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).unwrap();
        assert!(child.wait().unwrap().success());
        drop(stdin);
        out
    };
    let ask = |request: Value, body: &[u8]| ask_within(None, "studio", request, body);
    let blocks = json!({"protocol": 1, "op": "blocks", "path": "~/f.bin", "block": BLOCK});
    let other = legion_xfer::hash::hash_bytes(b"other");
    let stat_with_blocks = json!({
        "protocol": 1, "op": "stat", "path": "~/f.bin", "checksum": true, "blocks": true,
        "if_size": old.len(), "if_hash": other,
    });
    let reply = read_answer(&mut &ask(blocks.clone(), b"")[..]);
    assert_eq!(reply["size"], old.len());
    assert_eq!(reply["hashes"].as_str().unwrap().len(), 3 * 64);
    let stat = read_answer(&mut &ask(stat_with_blocks.clone(), b"")[..]);
    assert_eq!(stat["blocks"], reply["hashes"]);
    // A target may take longer for a line than it may be silent.
    for request in [blocks, stat_with_blocks] {
        let list = read_answer(&mut &ask_within(Some(1000), "attic", request, b"")[..]);
        let hashes = list["hashes"].as_str().unwrap_or_else(|| panic!("{list}"));
        assert_eq!(hashes.len().to_string(), longest);
    }

    let out = ask(
        json!({"protocol": 1, "op": "get_ranges", "path": "~/f.bin", "ranges": [[0, 3], [BLOCK, 4]]}),
        b"",
    );
    assert!(out.ends_with(&[b'\n', 1, 1, 1, 1, 1, 1, 1]), "{out:?}");

    let mut new = old.clone();
    new[BLOCK..BLOCK + 4].copy_from_slice(b"four");
    let out = ask(
        json!({
            "protocol": 1, "op": "patch", "path": "~/f.bin", "size": new.len(),
            "hash": legion_xfer::hash::hash_bytes(&new), "ranges": [[BLOCK, 4]],
        }),
        b"four",
    );
    assert!(
        String::from_utf8_lossy(&out).contains("\"ok\":true"),
        "{out:?}"
    );
    assert!(fs::read(studio.home().join("f.bin")).unwrap() == new);
    let audit = audit_entries(&tower);
    assert!(
        audit
            .iter()
            .any(|line| line["args"]["request"]["ranges"] == json!(1)),
        "{audit:?}"
    );
}

/// Of a relay and its target, one is from before blocks could be compared. It would take `ranges` in
/// an operation it knows for the whole file, and a relay would ask for no more than `fs.write`.
fn what_an_older_relay_or_target_does_not_know_is_refused_and_not_misread() {
    let old = vec![1u8; 3 * 64 * 1024];
    let mut new = old.clone();
    new[..4].copy_from_slice(b"four");
    for older_relay in [true, false] {
        let (tower, studio) = (node("tower"), node("studio"));
        write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");
        // The older relay lets its caller only write, which is no reason for it to refuse.
        let may = if older_relay {
            "allow = [\"fs.write\"]\n"
        } else {
            "allow = [\"fs.read\", \"fs.write\"]\n"
        };
        write_device_policy(&tower, may);
        write_home_file(&studio, "d/f.bin", &old);
        let homes = |home: &Home| {
            [
                legion_home_of(home).to_string_lossy().into_owned(),
                home.home().to_string_lossy().into_owned(),
            ]
        };
        let entry = if older_relay {
            fleet_entry_for_node("studio", &studio)
        } else {
            let [state, user] = homes(&studio);
            fleet_entry_for_helper("studio", "node-before-blocks", &[&state, &user])
        };
        tower.write_config("fleet.toml", &entry);
        let ask = |request: Value, body: &[u8]| -> Value {
            let mut child = if older_relay {
                let [state, user] = homes(&tower);
                Command::new(self_exe())
                    .args([HELPER_FLAG, "node-before-blocks", &state, &user])
                    .args(["stream", "--as", "device"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            } else {
                spawn_stream(&tower, Some("device"))
            };
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let _ = read_json_line(&mut stdout);
            write_json_line(
                &mut stdin,
                &json!({"protocol": 1, "op": "relay", "on": "studio", "request": request}),
            );
            let _ = stdin.write_all(body);
            drop(stdin);
            let said = read_answer(&mut stdout);
            child.wait().unwrap();
            said
        };
        let hash = legion_xfer::hash::hash_bytes(&new);
        for (mut request, body) in [
            (
                json!({"op": "patch", "size": new.len(), "hash": hash, "ranges": [[0, 4]]}),
                &b"four"[..],
            ),
            (json!({"op": "get_ranges", "ranges": [[0, 4]]}), b""),
            (json!({"op": "blocks", "block": 64 * 1024}), b""),
        ] {
            request["protocol"] = json!(1);
            request["path"] = json!("~/d/f.bin");
            let refused = ask(request.clone(), body);
            let what = format!("older relay {older_relay}: {request}: {refused}");
            assert_eq!(refused["error"]["code"], "unsupported", "{what}");
            assert!(
                fs::read(studio.home().join("d/f.bin")).unwrap() == old,
                "{what}"
            );
            assert_eq!(files_in(&studio.home().join("d")), ["f.bin"], "{what}");
        }
        assert!(audit_entries(&studio).is_empty(), "it reached the target");
    }
}

/// What the handset or a relay is told of a put with ranges says what the old file holds, so a relay
/// that lets its caller only write does not pass one on, whatever the target would allow.
fn a_relay_lets_only_a_caller_it_lets_read_put_ranges() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");
    write_home_file(&studio, "f.bin", b"old bytes");
    let put = |ranges: Option<Value>, body: &[u8]| -> Value {
        let mut request = json!({
            "protocol": 1, "op": "put", "path": "~/f.bin", "size": 9,
            "hash": legion_xfer::hash::hash_bytes(b"new bytes"),
        });
        if let Some(ranges) = ranges {
            request["op"] = json!("patch");
            request["ranges"] = ranges;
        }
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({"protocol": 1, "op": "relay", "on": "studio", "request": request}),
        );
        // A refusal can come before all of it is taken.
        let _ = stdin.write_all(body);
        drop(stdin);
        let mut said = read_json_line(&mut stdout);
        if said.get("offset").is_some() {
            said = read_answer(&mut stdout);
        }
        child.wait().unwrap();
        said
    };
    let ranges = || Some(json!([[0, 3]]));

    write_device_policy(&tower, "allow = [\"fs.write\"]\n");
    for (ranges, body) in [(ranges(), &b"new"[..]), (Some(json!([])), b"")] {
        let refused = put(ranges, body);
        assert_eq!(refused["error"]["code"], "denied", "{refused}");
        assert_eq!(refused["error"]["machine"], "tower", "{refused}");
    }
    assert!(audit_entries(&studio).is_empty(), "it reached the target");
    assert_eq!(fs::read(studio.home().join("f.bin")).unwrap(), b"old bytes");
    // The relay that allows it changes nothing for a target that does not.
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    write_device_policy(&studio, "allow = [\"fs.write\"]\n");
    let refused = put(ranges(), b"new");
    assert_eq!(refused["error"]["code"], "denied", "{refused}");
    assert_eq!(refused["error"]["machine"], "studio", "{refused}");
    // With both, and for a whole file with just the right to write, it works.
    write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");
    let done = put(ranges(), b"new");
    assert_eq!(done["ok"], json!(true), "{done}");
    assert_eq!(fs::read(studio.home().join("f.bin")).unwrap(), b"new bytes");
    write_device_policy(&tower, "allow = [\"fs.write\"]\n");
    let done = put(None, b"new bytes");
    assert_eq!(done["ok"], json!(true), "{done}");
}

/// Only the machine the handset talks to takes the right to read away, and leaves it the right to
/// write, while the last of the ranges is still to come.
fn losing_the_right_to_read_ends_a_put_of_ranges_direct_and_relayed() {
    let pairing_id = "55555555666666667777777788888888";
    let old = make_deterministic_bytes(4 * 1024 * 1024, 17);
    let mut new = old.clone();
    let changed = 2 * 1024 * 1024;
    for byte in &mut new[changed..] {
        *byte ^= 1;
    }
    direct_and_relayed(|relayed| {
        let route = Route::new(relayed, pairing_id);
        let target = route.studio.home().join("put/f.bin");
        write_home_file(&route.studio, "put/f.bin", &old);
        let (reply, polls) = revoke_during_upload(
            &route,
            pairing_id,
            json!({
                "protocol": 1,
                "op": "patch",
                "path": "~/put/f.bin",
                "size": new.len(),
                "hash": blake3_hex(&new),
                "ranges": [[changed, 1000], [changed + 1000, new.len() - changed - 1000]],
            }),
            &new[changed..],
            256 * 1024,
            |_| true,
            |machine| write_device_role_policy(machine, pairing_id, "allow = [\"fs.write\"]"),
        );
        assert_eq!(reply["error"]["code"], "denied", "{relayed}: {reply}");
        assert!(polls < REVOKED_POLLS, "{relayed}: after {polls} waits");
        assert!(fs::read(&target).unwrap() == old, "{relayed}");
        if !relayed {
            assert_eq!(files_in(target.parent().unwrap()), ["f.bin"]);
        }
    });
}

/// The handset goes away after all of its bytes have arrived, and before the file is in place.
fn a_cancelled_put_leaves_the_old_file_direct_and_relayed() {
    let pairing_id = "66666666777777778888888899999999";
    let old = make_deterministic_bytes(1024 * 1024, 23);
    let mut new = old.clone();
    let changed = 512 * 1024;
    new[changed] ^= 1;
    let case = |relayed: bool, ranges: bool| {
        let route = Route::new(relayed, pairing_id);
        let target = route.studio.home().join("put/f.bin");
        let partial = route.studio.home().join("put/f.bin.legion-part");
        write_home_file(&route.studio, "put/f.bin", &old);
        let mut request = json!({
            "protocol": 1, "op": "put", "path": "~/put/f.bin", "size": new.len(),
            "hash": blake3_hex(&new),
        });
        let mut body = &new[..];
        if ranges {
            request["op"] = json!("patch");
            request["ranges"] = json!([[changed, 1]]);
            body = &new[changed..=changed];
        }
        let what = format!("relayed {relayed}, ranges {ranges}");

        let mut command = gate_stream(route.entry(), pairing_id);
        command.env("LEGION_TEST_PUT_PLACE_DELAY_MS", "10000");
        let (mut child, mut stdin, mut stdout) =
            route.start(command.spawn().unwrap(), request.clone());
        assert_eq!(read_json_line(&mut stdout)["offset"], json!(0), "{what}");
        stdin.write_all(body).unwrap();
        stdin.flush().unwrap();
        let deadline = Instant::now() + PATIENCE;
        while fs::metadata(&partial).map_or(0, |meta| meta.len()) < new.len() as u64 {
            assert!(Instant::now() < deadline, "{what}: it never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
        // What a transfer that is cancelled does to the far end: its connection closes.
        drop((stdin, stdout));
        let _ = wait_child_exit_within(&mut child, PATIENCE);
        route.wait_for_target_exit();
        assert!(fs::read(&target).unwrap() == old, "{what}");
        assert!(fs::read(&partial).unwrap() == new, "{what}");

        let (mut child, stdin, mut stdout) = route.open(pairing_id, request);
        let offset = read_json_line(&mut stdout)["offset"].clone();
        assert_eq!(offset, json!(new.len()), "{what}");
        drop(stdin);
        let mut said = String::new();
        stdout.read_to_string(&mut said).unwrap();
        assert!(said.contains("\"ok\":true"), "{what}: {said}");
        child.wait().unwrap();
        assert!(fs::read(&target).unwrap() == new, "{what}");
    };
    direct_and_relayed(|relayed| case(relayed, true));
    // A whole file says too little on the way for a relay that has to write to learn of it.
    #[cfg(unix)]
    direct_and_relayed(|relayed| case(relayed, false));
}

fn a_relay_waits_for_a_target_that_is_busy_between_ranges() {
    let length = 1024 * 1024;
    let tower = node("tower");
    let helper = |alias: &str, busy: &str| {
        fleet_entry_for_helper(alias, "slow-copier", &[busy, &length.to_string()])
    };
    tower.write_config(
        "fleet.toml",
        &format!("{}{}", helper("studio", "busy"), helper("attic", "silent")),
    );
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    let timeout_ms = 1200;
    assert!(PACED_BY * 6 > Duration::from_millis(timeout_ms));
    let put = |on: &str, ranges: bool| -> String {
        let mut request = json!({
            "protocol": 1, "op": "put", "path": "~/f.bin", "size": length,
            "hash": legion_xfer::hash::hash_bytes(b""),
        });
        if ranges {
            request["op"] = json!("patch");
            request["ranges"] = json!([[0, length]]);
        }
        let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(timeout_ms));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({"protocol": 1, "op": "relay", "on": on, "request": request}),
        );
        // More than any pipe on the way holds, so the relay cannot get rid of it.
        let writing = std::thread::spawn(move || {
            let _ = stdin.write_all(&vec![7; length]);
        });
        let mut said = String::new();
        stdout.read_to_string(&mut said).unwrap();
        child.wait().unwrap();
        writing.join().unwrap();
        said
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // A slow machine may put more than the timeout between two heartbeats.
            let deadline = Instant::now() + PATIENCE;
            loop {
                let said = put("studio", true);
                if said.contains("\"ok\":true") {
                    break;
                }
                assert!(said.contains("stopped responding"), "{said}");
                assert!(Instant::now() < deadline, "{said}");
            }
        });
        // Silence is a stall, and for a whole file so is taking none of it.
        for (on, ranges) in [("attic", true), ("studio", false)] {
            scope.spawn(move || {
                let said = put(on, ranges);
                assert!(said.contains("stopped responding"), "{on}: {said}");
            });
        }
    });
}

fn relayed_stat_manifest_pack_unpack_delete_and_local_self() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_device_policy(
        &tower,
        "allow = [\"fs.read\", \"fs.write\", \"fs.remove\"]\n",
    );
    write_device_policy(
        &studio,
        "allow = [\"fs.read\", \"fs.write\", \"fs.remove\"]\n",
    );

    write_home_file(&studio, "tree/a.txt", b"alpha");
    write_home_file(&studio, "tree/sub/b.txt", b"beta");
    write_home_file(&tower, "local.txt", b"hello-from-tower");

    // 1. stat
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "stat", "path": "~/tree/a.txt", "checksum": true }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["kind"], json!("file"));
        assert_eq!(reply["size"], json!(5));
        assert!(reply["hash"].as_str().unwrap().starts_with("blake3:"));
        assert!(child.wait().unwrap().success());
    }

    // 2. manifest
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "manifest", "root": "~/tree" }
            }),
        );
        drop(stdin);
        let mut paths = Vec::new();
        loop {
            let line = read_json_line(&mut stdout);
            if line.get("done") == Some(&json!(true)) {
                break;
            }
            if let Some(p) = line.get("path").and_then(Value::as_str) {
                paths.push(p.to_owned());
            }
        }
        assert!(paths.iter().any(|p| p == "a.txt"));
        assert!(paths.iter().any(|p| p == "sub/b.txt"));
        assert!(child.wait().unwrap().success());
    }

    // 3. pack -> unpack through relay
    let archive = {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "pack", "root": "~/tree", "names": ["a.txt"] }
            }),
        );
        drop(stdin);
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["ready"], json!(true));
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        assert!(child.wait().unwrap().success());
        bytes
    };
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "unpack",
                    "root": "~/unpacked",
                    "entries": [{ "path": "a.txt", "kind": "file", "size": 5 }]
                }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["ready"], json!(true));
        stdin.write_all(&archive).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let done = read_json_line(&mut stdout);
        assert_eq!(done["ok"], json!(true));
        assert_eq!(done["files"], json!(1));
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        fs::read(studio.home().join("unpacked/a.txt")).unwrap(),
        b"alpha"
    );

    // 4. delete
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "delete", "root": "~/unpacked", "names": ["a.txt"] }
            }),
        );
        drop(stdin);
        let done = read_json_line(&mut stdout);
        assert_eq!(done["removed"], json!(1));
        assert!(child.wait().unwrap().success());
    }
    assert!(!studio.home().join("unpacked/a.txt").exists());

    // 5. `on` naming the relaying node itself (`tower`) is served locally (including keep_open).
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        for (offset, len) in [(0u64, 5u64), (6u64, 4u64)] {
            write_json_line(
                &mut stdin,
                &json!({
                    "protocol": 1,
                    "op": "relay",
                    "on": "tower",
                    "request": {
                        "protocol": 1,
                        "op": "get",
                        "path": "~/local.txt",
                        "offset": offset,
                        "length": len,
                        "keep_open": true
                    }
                }),
            );
            let ready = read_json_line(&mut stdout);
            assert_eq!(ready["keep_open"], json!(true));
            let mut got = vec![0u8; len as usize];
            stdout.read_exact(&mut got).unwrap();
            let expected = &b"hello-from-tower"[offset as usize..offset as usize + len as usize];
            assert_eq!(got, expected);
            assert_eq!(read_json_line(&mut stdout), json!({ "done": true }));
        }
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}

fn refusals_relay_denies_target_denies_path_outside_grant_and_no_escalation() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_home_file(&studio, "allowed/ok.txt", b"ok");
    write_home_file(&studio, "secret/private.txt", b"secret");

    // 1. Relay denies (`tower` only allows `fs.read` for `device`; `device` attempts relayed `put`).
    write_device_policy(&tower, "allow = [\"fs.read\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/allowed/new.txt",
                    "size": 2,
                    "hash": legion_core::tokens::hash("hi")
                }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"));
        assert_eq!(reply["error"]["machine"], json!("tower"));
        let _ = child.wait().unwrap();
    }
    assert!(
        audit_entries(&studio).is_empty(),
        "target should never be contacted when relay denies"
    );

    // 2. Target denies (`tower` allows `fs.write`, `studio` denies `fs.write` for `device`).
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\"]\n");
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/allowed/new.txt",
                    "size": 2,
                    "hash": legion_core::tokens::hash("hi")
                }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"));
        assert_eq!(reply["error"]["machine"], json!("studio"));
        let _ = child.wait().unwrap();
    }

    // 3. Path outside target's grant (and path confinement is the target's, NOT the relay's!).
    // Give `tower` a DIFFERENT allowed path (`~/tower-only`) while `studio` grants `~/allowed`.
    write_device_policy(
        &tower,
        "allow = [\"fs.read\"]\npaths = [\"~/tower-only\"]\n",
    );
    write_device_policy(&studio, "allow = [\"fs.read\"]\npaths = [\"~/allowed\"]\n");
    // Reading ~/allowed/ok.txt on studio MUST SUCCEED even though ~/allowed is outside tower's paths!
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "get", "path": "~/allowed/ok.txt" }
            }),
        );
        drop(stdin);
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["length"], json!(2));
        let mut got = vec![0u8; 2];
        stdout.read_exact(&mut got).unwrap();
        assert_eq!(got, b"ok");
        assert!(child.wait().unwrap().success());
    }
    // Reading ~/secret/private.txt on studio MUST BE DENIED by studio!
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "get", "path": "~/secret/private.txt" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"));
        assert_eq!(reply["error"]["machine"], json!("studio"));
        let _ = child.wait().unwrap();
    }

    // 4. Spoofing `"as": "owner"` inside `request` (or outer `as`) while pinned as `device` cannot
    //    bypass studio's path restriction!
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "as": "owner",
                "request": { "protocol": 1, "op": "get", "path": "~/secret/private.txt", "as": "owner" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"));
        assert_eq!(reply["error"]["machine"], json!("studio"));
        let _ = child.wait().unwrap();
    }
}

fn hops_limit_chained_via_and_old_relay_refusal() {
    let tower = node("tower");
    let mid = node("mid");
    let studio = node("studio");
    write_home_file(&studio, "hello.txt", b"via-chain");

    tower.write_config(
        "fleet.toml",
        &format!(
            "{}[machines.studio]\nvia = \"mid\"\n{}[machines.behind_old]\nvia = \"oldrelay\"\n",
            fleet_entry_for_node("mid", &mid),
            fleet_entry_for_helper("oldrelay", "old-relay", &[])
        ),
    );
    mid.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    write_device_policy(&tower, "allow = [\"fs.read\"]\n");
    write_device_policy(&mid, "allow = [\"fs.read\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\"]\n");

    // 1. Chained `via` (`device -> tower -> mid -> studio`) succeeds within MAX_HOPS.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "get", "path": "~/hello.txt" }
            }),
        );
        drop(stdin);
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["length"], json!(9));
        let mut got = vec![0u8; 9];
        stdout.read_exact(&mut got).unwrap();
        assert_eq!(got, b"via-chain");
        assert!(child.wait().unwrap().success());
    }

    // 2. Exceeding MAX_HOPS (3) is refused cleanly.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "hops": 3,
                "request": { "protocol": 1, "op": "stat", "path": "~/hello.txt" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("failed"));
        assert_eq!(
            reply["error"]["machine"],
            json!("tower"),
            "hop-cap error must name relay: {reply}"
        );
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("maximum of 3 hops"),
            "unexpected hop error: {reply}"
        );
        let _ = child.wait().unwrap();
    }

    // 3. Old relay omitting `stream.relay` in its greeting is refused before forwarding.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "behind_old",
                "request": { "protocol": 1, "op": "stat", "path": "~/hello.txt" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("unsupported"));
        assert_eq!(reply["error"]["machine"], json!("oldrelay"));
        assert_eq!(reply["error"]["details"]["reason"], json!("relay_too_old"));
        assert_eq!(
            reply["error"]["message"],
            json!("oldrelay needs an update before it can pass files along from behind_old.")
        );
        let _ = child.wait().unwrap();
    }

    // 4. Directly asking an old relay for `op: "relay"` answers `unsupported` (never misreads as
    //    local op).
    {
        let mut child = Command::new(self_exe())
            .args([HELPER_FLAG, "old-relay"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let greeting = read_json_line(&mut stdout);
        assert_eq!(greeting, json!({ "protocol": 1 }));
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "stat", "path": "~/hello.txt" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("unsupported"));
        let _ = child.wait().unwrap();
    }
}

fn heartbeats_pass_through_and_both_ends_dying_close_in_bounded_time() {
    let tower = node("tower");
    let pid_file = tower.home().join("slow-get.pid");
    tower.write_config(
        "fleet.toml",
        &format!(
            "{}{}{}",
            fleet_entry_for_helper("busybox", "heartbeat-stat", &[]),
            fleet_entry_for_helper("slowtarget", "slow-get", &[&pid_file.to_string_lossy()]),
            fleet_entry_for_helper("dyingtarget", "dying-put", &[]),
        ),
    );
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");

    // 1. Heartbeat `{"busy": true}` lines pass straight through the relay.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "busybox",
                "request": { "protocol": 1, "op": "stat", "path": "~/big.iso" }
            }),
        );
        drop(stdin);
        assert_eq!(read_json_line(&mut stdout), json!({ "busy": true }));
        assert_eq!(read_json_line(&mut stdout), json!({ "busy": true }));
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["kind"], json!("file"));
        assert_eq!(reply["size"], json!(123));
        assert!(child.wait().unwrap().success());
    }

    // 2. Client killed mid-get: dropping client's stdout/stdin closes both relay and downstream
    //    target within bounded time.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "slowtarget",
                "request": { "protocol": 1, "op": "get", "path": "~/huge.bin" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["length"], json!(32 * 1024 * 1024));
        let mut first = vec![0u8; 64 * 1024];
        stdout.read_exact(&mut first).unwrap();

        // Simulate client going away mid-get.
        let started = Instant::now();
        drop(stdout);
        drop(stdin);

        let deadline = Instant::now() + PROMPTLY;
        let exited = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            exited.is_some(),
            "relay did not exit after client disappeared mid-get"
        );
        assert!(
            started.elapsed() < PROMPTLY,
            "relay teardown took too long: {:?}",
            started.elapsed()
        );
        // Downstream target should also notice the broken pipe / shutdown and exit promptly.
        let target_deadline = Instant::now() + PROMPTLY;
        while pid_file.exists() && Instant::now() < target_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid_file.exists(),
            "downstream target did not exit within bounded time after client disappeared"
        );
    }

    // 3. Target killed mid-put: relay reports error and closes client side within bounded time
    //    even while client keeps stdin open.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        let total = 4 * 1024 * 1024usize;
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "dyingtarget",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/upload.bin",
                    "size": total,
                    "hash": format!("blake3:{}", "0".repeat(64)),
                }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["offset"], json!(0));
        // Write 64 KiB (enough for dying-put to exit), intentionally leaving stdin open!
        let chunk = vec![0xABu8; 64 * 1024];
        stdin.write_all(&chunk).unwrap();
        stdin.flush().unwrap();

        let started = Instant::now();
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("failed"));
        assert_eq!(reply["error"]["machine"], json!("dyingtarget"));
        assert!(
            started.elapsed() < PROMPTLY,
            "relay did not report target death mid-put in bounded time: {:?}",
            started.elapsed()
        );
        drop(stdin);
        let _ = child.wait().unwrap();
    }
}

fn wait_for_file(path: &std::path::Path, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_child_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Everything the process says on stderr until it ends.
fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    let mut stderr = child.stderr.take().unwrap();
    stderr.read_to_string(&mut text).unwrap();
    text
}

/// Sends a signal and says whether the process was still there for it.
#[cfg(unix)]
fn try_signal(pid: u32, sig: &str) -> bool {
    Command::new("kill")
        .args([sig, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run kill")
        .success()
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: &str) {
    assert!(try_signal(pid, sig), "kill {sig} {pid} failed");
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    let proc_stat = PathBuf::from(format!("/proc/{pid}/stat"));
    if let Ok(stat) = fs::read_to_string(&proc_stat)
        && let Some(rparen) = stat.rfind(')')
        && let Some(state) = stat[rparen + 1..].trim_start().chars().next()
    {
        return state != 'Z';
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
fn count_alive_pids(pids: &[u32]) -> usize {
    pids.iter()
        .copied()
        .filter(|&pid| pid_is_alive(pid))
        .count()
}

#[cfg(unix)]
fn wait_pids_gone(pids: &[u32], limit: Duration) -> usize {
    let deadline = Instant::now() + limit;
    loop {
        let alive = count_alive_pids(pids);
        if alive == 0 || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stuck_target_50mb_get_sigstop_client_gone_and_timeout() {
    #[cfg(unix)]
    {
        let tower = node("tower");
        let studio = node("studio");
        let target_pid_file = tower.home().join("studio-get.pid");
        tower.write_config(
            "fleet.toml",
            &fleet_entry_for_node_with_pid("studio", &target_pid_file, &studio),
        );
        write_device_policy(&tower, "allow = [\"fs.read\"]\n");
        write_device_policy(&studio, "allow = [\"fs.read\"]\n");

        // Create a real 50 MiB file on `studio` (sparse-friendly on ext4/btrfs/tmpfs via set_len
        // + end byte so reads return 50 MiB cleanly without slowing the test down).
        let huge_path = studio.home().join("huge50.bin");
        let total: u64 = 50 * 1024 * 1024;
        {
            let mut file = fs::File::create(&huge_path).unwrap();
            file.set_len(total).unwrap();
            use std::io::Seek;
            file.seek(std::io::SeekFrom::Start(total - 4)).unwrap();
            file.write_all(b"END!").unwrap();
        }

        // Scenario 1A: 50 MiB relayed `get`, target's `legion stream` SIGSTOPped after 1 MiB,
        // client killed while timeout is long (60s) -> relay notices client gone and tears down
        // both relay and target within a few seconds without SIGCONT.
        {
            let _ = fs::remove_file(&target_pid_file);
            let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(60_000));
            let relay_pid = child.id();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let _ = read_greeting(&mut stdout);
            write_json_line(
                &mut stdin,
                &json!({
                    "protocol": 1,
                    "op": "relay",
                    "on": "studio",
                    "request": { "protocol": 1, "op": "get", "path": "~/huge50.bin" }
                }),
            );
            drop(stdin);

            let ready = read_json_line(&mut stdout);
            assert_eq!(ready["length"], json!(total));
            let mut first_mb = vec![0u8; 1024 * 1024];
            stdout.read_exact(&mut first_mb).unwrap();

            let target_pid: u32 = wait_for_file(&target_pid_file, PATIENCE)
                .trim()
                .parse()
                .unwrap();
            assert_eq!(count_alive_pids(&[relay_pid]), 1);
            assert_eq!(count_alive_pids(&[target_pid]), 1);

            send_signal(target_pid, "-STOP");

            // Kill the client side by dropping its stdout reader.
            let started = Instant::now();
            drop(stdout);

            let status = wait_child_exit(&mut child, PROMPTLY);
            assert!(
                status.is_some(),
                "relay stayed stuck instead of noticing client gone on SIGSTOPped target"
            );
            assert!(
                started.elapsed() < PROMPTLY,
                "client-gone teardown took too long: {:?}",
                started.elapsed()
            );
            let remaining_relay = wait_pids_gone(&[relay_pid], PROMPTLY);
            let remaining_target = wait_pids_gone(&[target_pid], PROMPTLY);
            if remaining_target > 0 {
                let _ = Command::new("kill")
                    .args(["-KILL", &target_pid.to_string()])
                    .status();
            }
            assert_eq!(
                remaining_relay, 0,
                "relay process lingered after client gone"
            );
            assert_eq!(
                remaining_target, 0,
                "SIGSTOPped target process lingered after client gone"
            );
        }

        // Scenario 1B: 50 MiB relayed `get`, target's `legion stream` SIGSTOPped after 1 MiB,
        // client stays alive -> shortened between-messages timeout (500ms) ends both sides with
        // `timeout` labelled with `studio` and leaves 0 processes on relay and target.
        {
            let deadline = Instant::now() + PATIENCE;
            let (mut child, mut stdout, target_pid, first_mb) = loop {
                let _ = fs::remove_file(&target_pid_file);
                let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(500));
                let mut stdin = child.stdin.take().unwrap();
                let mut stdout = BufReader::new(child.stdout.take().unwrap());
                let _ = read_greeting(&mut stdout);
                write_json_line(
                    &mut stdin,
                    &json!({
                        "protocol": 1,
                        "op": "relay",
                        "on": "studio",
                        "request": { "protocol": 1, "op": "get", "path": "~/huge50.bin" }
                    }),
                );
                drop(stdin);

                let ready = read_json_line(&mut stdout);
                let target_pid: u32 = wait_for_file(&target_pid_file, PATIENCE)
                    .trim()
                    .parse()
                    .unwrap();
                if ready["error"]["code"] != "timeout" {
                    assert_eq!(ready["length"], json!(total), "{ready}");
                    let mut first_mb = vec![0u8; 1024 * 1024];
                    if stdout.read_exact(&mut first_mb).is_ok() && try_signal(target_pid, "-STOP") {
                        break (child, stdout, target_pid, first_mb);
                    }
                }
                // A slow machine may let the timeout pass before the target is stopped.
                let err_text = stderr_of(&mut child);
                assert!(
                    err_text.contains("stopped responding") && Instant::now() < deadline,
                    "the stream ended before its target was stopped: {err_text:?}"
                );
                let _ = child.wait();
            };
            let relay_pid = child.id();

            // Client keeps reading; relay must time out and close stdout instead of hanging.
            let started = Instant::now();
            let mut rest = Vec::new();
            let _ = stdout.read_to_end(&mut rest);
            assert!(
                started.elapsed() < PROMPTLY,
                "timeout took too long on SIGSTOPped get: {:?}",
                started.elapsed()
            );
            assert!(
                (first_mb.len() + rest.len()) < total as usize,
                "stream should terminate short on timeout"
            );
            let status = wait_child_exit(&mut child, PROMPTLY).expect("relay exit");
            assert!(!status.success());
            let err_text = stderr_of(&mut child);
            assert!(
                err_text.contains("studio") && err_text.contains("stopped responding"),
                "expected timeout stderr naming studio, got: {err_text:?}"
            );

            let audits = audit_entries(&tower);
            let last = audits.last().expect("relay audit entry");
            assert_eq!(last["target"], json!("studio"));
            assert_eq!(last["outcome"], json!("timeout"));

            let remaining_relay = wait_pids_gone(&[relay_pid], PROMPTLY);
            let remaining_target = wait_pids_gone(&[target_pid], PROMPTLY);
            if remaining_target > 0 {
                let _ = Command::new("kill")
                    .args(["-KILL", &target_pid.to_string()])
                    .status();
            }
            assert_eq!(remaining_relay, 0, "relay process lingered after timeout");
            assert_eq!(
                remaining_target, 0,
                "SIGSTOPped target process lingered after timeout"
            );
        }
    }
}

fn stuck_target_checksum_stat_sigstop_timeout_and_client_gone() {
    let tower = node("tower");
    let pid_file = tower.home().join("stat-target.pid");
    let seen_file = tower.home().join("stat-seen.txt");
    tower.write_config(
        "fleet.toml",
        &fleet_entry_for_helper(
            "studio",
            "stalling-stat",
            &[&pid_file.to_string_lossy(), &seen_file.to_string_lossy()],
        ),
    );
    write_device_policy(&tower, "allow = [\"fs.read\"]\n");

    // Scenario 2A: checksum `stat` stopped before first reply -> shortened 500ms timeout replies
    // with `timeout` labelled with `studio` and leaves 0 processes on relay and target.
    {
        let deadline = Instant::now() + PATIENCE;
        let (mut child, mut stdout, target_pid) = loop {
            let _ = fs::remove_file(&pid_file);
            let _ = fs::remove_file(&seen_file);
            let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(500));
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let _ = read_greeting(&mut stdout);
            write_json_line(
                &mut stdin,
                &json!({
                    "protocol": 1,
                    "op": "relay",
                    "on": "studio",
                    "request": { "protocol": 1, "op": "stat", "path": "~/big.iso", "checksum": true }
                }),
            );
            drop(stdin);

            let target_pid: u32 = wait_for_file(&pid_file, PATIENCE).trim().parse().unwrap();
            while !seen_file.exists()
                && child.try_wait().unwrap().is_none()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            #[cfg(unix)]
            let waiting = seen_file.exists() && try_signal(target_pid, "-STOP");
            #[cfg(not(unix))]
            let waiting = seen_file.exists();
            if waiting {
                break (child, stdout, target_pid);
            }
            // A slow machine may let the timeout pass before the target is stopped.
            let reply = read_json_line(&mut stdout);
            assert!(
                reply["error"]["code"] == "timeout" && Instant::now() < deadline,
                "the stream ended before its target was stopped: {reply}"
            );
            let _ = child.wait();
        };
        #[cfg(unix)]
        let relay_pid = child.id();

        let started = Instant::now();
        let reply = read_json_line(&mut stdout);
        assert!(
            started.elapsed() < PROMPTLY,
            "checksum stat timeout took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(reply["error"]["code"], json!("timeout"), "reply={reply}");
        assert_eq!(reply["error"]["machine"], json!("studio"), "reply={reply}");
        let status = wait_child_exit(&mut child, PROMPTLY).expect("relay exit");
        assert!(!status.success());

        #[cfg(unix)]
        {
            let remaining_relay = wait_pids_gone(&[relay_pid], PROMPTLY);
            let remaining_target = wait_pids_gone(&[target_pid], PROMPTLY);
            if remaining_target > 0 {
                let _ = Command::new("kill")
                    .args(["-KILL", &target_pid.to_string()])
                    .status();
            }
            assert_eq!(
                remaining_relay, 0,
                "relay process lingered after stat timeout"
            );
            assert_eq!(
                remaining_target, 0,
                "target process lingered after stat timeout"
            );
        }
        #[cfg(not(unix))]
        let _ = target_pid;
    }

    // Scenario 2B (Unix): checksum `stat` SIGSTOPped before first reply with a 60s timeout, client
    // killed -> relay notices client gone and tears down both sides within a few seconds.
    #[cfg(unix)]
    {
        let _ = fs::remove_file(&pid_file);
        let _ = fs::remove_file(&seen_file);
        let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(60_000));
        let relay_pid = child.id();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "stat", "path": "~/big.iso", "checksum": true }
            }),
        );
        drop(stdin);

        let _ = wait_for_file(&seen_file, PATIENCE);
        let target_pid: u32 = wait_for_file(&pid_file, PATIENCE).trim().parse().unwrap();
        send_signal(target_pid, "-STOP");

        let started = Instant::now();
        drop(stdout);

        let status = wait_child_exit(&mut child, PROMPTLY);
        assert!(
            status.is_some(),
            "relay stayed stuck on SIGSTOPped checksum stat after client disappeared"
        );
        assert!(
            started.elapsed() < PROMPTLY,
            "client-gone teardown on stat took too long: {:?}",
            started.elapsed()
        );
        let remaining_relay = wait_pids_gone(&[relay_pid], PROMPTLY);
        let remaining_target = wait_pids_gone(&[target_pid], PROMPTLY);
        if remaining_target > 0 {
            let _ = Command::new("kill")
                .args(["-KILL", &target_pid.to_string()])
                .status();
        }
        assert_eq!(
            remaining_relay, 0,
            "relay process lingered after stat client gone"
        );
        assert_eq!(
            remaining_target, 0,
            "SIGSTOPped target lingered after stat client gone"
        );
    }
}

/// Each message the target sends starts the deadline between messages afresh: its messages come
/// [`PACED_BY`] apart, and together they take longer than the timeout.
fn heartbeats_and_data_reset_the_deadline_between_messages() {
    let tower = node("tower");
    tower.write_config(
        "fleet.toml",
        &format!(
            "{}{}",
            fleet_entry_for_helper("busy_stat", "paced-heartbeat-stat", &[]),
            fleet_entry_for_helper("paced_get", "paced-get", &[]),
        ),
    );
    write_device_policy(&tower, "allow = [\"fs.read\"]\n");
    let timeout_ms = 1200;
    assert!(PACED_BY * 3 > Duration::from_millis(timeout_ms));

    let relayed = |on: &str, request: Value| {
        let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(timeout_ms));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({ "protocol": 1, "op": "relay", "on": on, "request": request }),
        );
        (child, stdout)
    };
    // A slow machine may put more than the timeout between two messages, so an exchange that ends
    // that way is made again. A deadline that no message starts afresh ends every one of them.
    let until_in_time = |exchange: &dyn Fn() -> (Child, BufReader<ChildStdout>)| {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let (mut child, mut stdout) = exchange();
            let mut said = Vec::new();
            stdout.read_to_end(&mut said).unwrap();
            let err_text = stderr_of(&mut child);
            if !err_text.contains("stopped responding") {
                return (child, said);
            }
            let _ = child.wait();
            assert!(Instant::now() < deadline, "{err_text}");
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut child, stdout) = until_in_time(&|| {
                relayed(
                    "busy_stat",
                    json!({ "protocol": 1, "op": "stat", "path": "~/big.iso", "checksum": true }),
                )
            });
            let mut stdout = stdout.as_slice();
            for _ in 0..3 {
                assert_eq!(read_json_line(&mut stdout), json!({ "busy": true }));
            }
            let reply = read_json_line(&mut stdout);
            assert_eq!(reply["kind"], json!("file"));
            assert_eq!(reply["size"], json!(456));
            assert!(child.wait().unwrap().success());
        });
        scope.spawn(|| {
            let (mut child, stdout) = until_in_time(&|| {
                relayed(
                    "paced_get",
                    json!({ "protocol": 1, "op": "get", "path": "~/paced.bin" }),
                )
            });
            let mut stdout = stdout.as_slice();
            let ready = read_json_line(&mut stdout);
            let expected_len = 3 * 16 * 1024;
            assert_eq!(ready["length"], json!(expected_len));
            let mut got = vec![0u8; expected_len];
            stdout.read_exact(&mut got).unwrap();
            assert!(got.iter().all(|&b| b == 0x42));
            assert!(child.wait().unwrap().success());
        });
    });
}

fn a_relay_gives_up_on_a_target_that_is_only_ever_busy() {
    // More than the pipes on the way hold, so that the relay sees it being taken bit by bit.
    let length = 1024 * 1024;
    let tower = node("tower");
    let entry = |alias: &str, answers: &str| {
        fleet_entry_for_helper(alias, "always-busy", &[&length.to_string(), answers])
    };
    tower.write_config(
        "fleet.toml",
        &format!("{}{}", entry("studio", "answers"), entry("attic", "never")),
    );
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    let ask = |on: &str, request: Value, body: &[u8]| -> Value {
        let mut command = Command::new(LEGION_BIN);
        command
            .args(["stream", "--as", "device"])
            .env("LEGION_HOME", legion_home_of(&tower))
            .env("HOME", tower.home())
            .env("USERPROFILE", tower.home())
            .env("LEGION_TEST_RELAY_MOST_BUSY_MS", "1500")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({"protocol": 1, "op": "relay", "on": on, "request": request}),
        );
        let _ = stdin.write_all(body);
        let mut said = read_answer(&mut stdout);
        if said.get("offset").is_some() {
            said = read_answer(&mut stdout);
        }
        drop(stdin);
        child.wait().unwrap();
        said
    };
    let body = vec![7; length];
    let put = json!({
        "protocol": 1, "op": "put", "path": "~/f.bin", "size": length,
        "hash": legion_xfer::hash::hash_bytes(&body),
    });
    let stat = json!({"protocol": 1, "op": "stat", "path": "~/f.bin"});
    std::thread::scope(|scope| {
        let ask = &ask;
        for (request, body) in [(&put, &body[..]), (&stat, b"")] {
            scope.spawn(move || {
                let refused = ask("attic", request.clone(), body);
                assert_eq!(refused["error"]["code"], "timeout", "{refused}");
                assert_eq!(refused["error"]["machine"], "attic", "{refused}");
                let said = refused["error"]["message"].as_str().unwrap();
                assert!(said.contains("it was busy for"), "{said}");
            });
        }
        // As long as it takes bytes it may be busy for longer. A slow machine may take none for
        // that long, and is asked again.
        scope.spawn(|| {
            let deadline = Instant::now() + PATIENCE;
            loop {
                let said = ask("studio", put.clone(), &body);
                if said["ok"] == json!(true) {
                    break;
                }
                assert_eq!(said["error"]["code"], "timeout", "{said}");
                assert!(Instant::now() < deadline, "{said}");
            }
        });
    });
}

fn relay_shutdown_is_labelled_with_relay_machine() {
    #[cfg(unix)]
    {
        let tower = node("tower");
        let pid_file = tower.home().join("shutdown-target.pid");
        let seen_file = tower.home().join("shutdown-seen.txt");
        tower.write_config(
            "fleet.toml",
            &fleet_entry_for_helper(
                "studio",
                "stalling-stat",
                &[&pid_file.to_string_lossy(), &seen_file.to_string_lossy()],
            ),
        );
        write_device_policy(&tower, "allow = [\"fs.read\"]\n");

        let deadline = Instant::now() + PATIENCE;
        let (mut child, mut stdout, target_pid) = loop {
            let _ = fs::remove_file(&pid_file);
            let _ = fs::remove_file(&seen_file);
            let mut child = spawn_stream_with_timeout(&tower, Some("device"), Some(60_000));
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let _ = read_greeting(&mut stdout);
            write_json_line(
                &mut stdin,
                &json!({
                    "protocol": 1,
                    "op": "relay",
                    "on": "studio",
                    "request": { "protocol": 1, "op": "stat", "path": "~/big.iso", "checksum": true }
                }),
            );
            drop(stdin);

            let _ = wait_for_file(&seen_file, PATIENCE);
            let target_pid: u32 = wait_for_file(&pid_file, PATIENCE).trim().parse().unwrap();

            // Terminate the relay (`tower`) while waiting on `studio`.
            send_signal(child.id(), "-TERM");

            if !stdout.fill_buf().unwrap().is_empty() {
                break (child, stdout, target_pid);
            }
            // Only a relay that was not done within its 750 ms may end without a reply, which a
            // slow machine can bring about. It then leaves its target behind.
            let err_text = stderr_of(&mut child);
            let _ = child.wait();
            try_signal(target_pid, "-KILL");
            assert!(
                err_text.contains("stopped by signal") && Instant::now() < deadline,
                "the relay ended without a reply: {err_text:?}"
            );
        };

        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("cancelled"), "reply={reply}");
        assert_eq!(
            reply["error"]["machine"],
            json!("tower"),
            "relay shutdown must be labelled with relay's name, not target's: {reply}"
        );
        let status = wait_child_exit(&mut child, PROMPTLY).expect("relay exit");
        assert!(!status.success());

        let remaining_target = wait_pids_gone(&[target_pid], PROMPTLY);
        if remaining_target > 0 {
            let _ = Command::new("kill")
                .args(["-KILL", &target_pid.to_string()])
                .status();
        }
        assert_eq!(
            remaining_target, 0,
            "target process lingered after relay shutdown"
        );
    }
}

fn relayed_move_source_removal_is_refused_in_default_build() {
    let tower = node("tower");
    let studio = node("studio");
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    let allow_all = "allow = [\"fs.read\", \"fs.write\", \"fs.remove\", \"fs.move\"]\n";
    write_device_policy(&tower, allow_all);
    write_device_policy(&studio, allow_all);

    write_home_file(&studio, "keep.txt", b"original-source");
    write_home_file(&tower, "keep.txt", b"original-tower");

    let send_one = |node_home: &Home, header: &Value| -> (Value, Value) {
        let mut child = spawn_stream(node_home, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let greeting = read_greeting(&mut stdout);
        write_json_line(&mut stdin, header);
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        let _ = child.wait().unwrap();
        (greeting, reply)
    };

    #[cfg(not(feature = "move-between-places"))]
    {
        let move_headers = [
            json!({
                "protocol": 1,
                "op": "delete",
                "root": "~/keep.txt",
                "names": [],
                "remove_root": true,
            }),
            json!({
                "protocol": 1,
                "op": "delete",
                "root": "~/keep.txt",
                "names": [],
                "expect_root_hash": legion_core::tokens::hash("original-source"),
            }),
            json!({
                "protocol": 1,
                "op": "delete",
                "root": "~",
                "names": ["keep.txt"],
                "dry_run": true,
            }),
            json!({
                "protocol": 1,
                "op": "delete",
                "root": "~",
                "names": ["keep.txt"],
                "lock_id": "fake-move-lock",
            }),
            json!({
                "protocol": 1,
                "op": "lock",
                "paths": ["~/keep.txt"],
            }),
            json!({
                "protocol": 1,
                "op": "probe_write",
                "action": "create",
                "dir": "~",
            }),
            json!({
                "protocol": 1,
                "op": "probe_read",
                "dir": "~",
                "marker": ".legion-move-probe-x.tmp",
            }),
        ];

        for inner in &move_headers {
            let (direct_greeting, direct_reply) = send_one(&studio, inner);
            assert_eq!(
                direct_reply["error"]["code"],
                json!("unsupported"),
                "direct must refuse in default build: {direct_reply}"
            );
            let caps = direct_greeting["capabilities"].as_array().unwrap();
            assert!(caps.contains(&json!("if_exists")), "{direct_greeting}");
            assert!(caps.contains(&json!("rename")), "{direct_greeting}");
            assert!(caps.contains(&json!("stream.relay")), "{direct_greeting}");
            assert!(!caps.contains(&json!("lock")), "{direct_greeting}");
            assert!(!caps.contains(&json!("move")), "{direct_greeting}");
            assert!(!caps.contains(&json!("probe")), "{direct_greeting}");

            for target in ["studio", "tower"] {
                let (_, relayed_reply) = send_one(
                    &tower,
                    &json!({
                        "protocol": 1,
                        "op": "relay",
                        "on": target,
                        "request": inner,
                    }),
                );
                assert_eq!(
                    relayed_reply["error"]["code"], direct_reply["error"]["code"],
                    "relayed refusal code to {target} must match direct for {inner}: relayed={relayed_reply} direct={direct_reply}"
                );
                assert_eq!(
                    relayed_reply["error"]["message"], direct_reply["error"]["message"],
                    "relayed refusal sentence to {target} must match direct for {inner}: relayed={relayed_reply} direct={direct_reply}"
                );
            }
        }

        assert_eq!(
            fs::read(studio.home().join("keep.txt")).unwrap(),
            b"original-source",
            "refused relayed move source removal must leave studio's file untouched"
        );
        assert_eq!(
            fs::read(tower.home().join("keep.txt")).unwrap(),
            b"original-tower",
            "refused self-relayed move source removal must leave tower's file untouched"
        );
    }

    #[cfg(feature = "move-between-places")]
    {
        let digest = legion_core::tokens::hash("original-source");
        let (greeting, reply) = send_one(
            &tower,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "delete",
                    "root": "~/keep.txt",
                    "names": [],
                    "remove_root": true,
                    "expect_root_hash": digest,
                },
            }),
        );
        let caps = greeting["capabilities"].as_array().unwrap();
        for cap in [
            "if_exists",
            "lock",
            "move",
            "probe",
            "rename",
            "stream.relay",
        ] {
            assert!(caps.contains(&json!(cap)), "missing {cap} in {greeting}");
        }
        assert_eq!(reply["removed"], json!(1), "reply={reply}");
        assert!(!studio.home().join("keep.txt").exists());

        // Interactive multi-turn `lock` is still rejected cleanly rather than panicking.
        let (_, lock_reply) = send_one(
            &tower,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "lock",
                    "paths": ["~/keep.txt"],
                },
            }),
        );
        assert_eq!(lock_reply["error"]["code"], json!("unsupported"));
    }
}

fn relayed_put_if_exists_fail_refuses_existing_file_and_preserves_fields() {
    let tower = node("tower");
    let studio = node("studio");
    let seen_header = tower.home().join("seen-put-header.json");
    tower.write_config(
        "fleet.toml",
        &format!(
            "{}{}",
            fleet_entry_for_node("studio", &studio),
            fleet_entry_for_helper(
                "echoput",
                "echo-put-header",
                &[&seen_header.to_string_lossy()]
            ),
        ),
    );
    write_device_policy(&tower, "allow = [\"fs.read\", \"fs.write\"]\n");
    write_device_policy(&studio, "allow = [\"fs.read\", \"fs.write\"]\n");

    let original = b"precious-original-contents";
    let replacement = b"do-not-overwrite-existing";
    let replacement_hash = legion_core::tokens::hash(std::str::from_utf8(replacement).unwrap());
    write_home_file(&studio, "existing.txt", original);

    // 1. Relayed `put` with `if_exists: "fail"` onto an existing file on `studio` is refused by
    //    `studio` with `exists` and leaves the existing file untouched.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/existing.txt",
                    "size": replacement.len(),
                    "hash": replacement_hash,
                    "if_exists": "fail",
                }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("exists"), "reply={reply}");
        assert_eq!(
            reply["error"]["machine"],
            json!("studio"),
            "exists refusal must come from target studio: {reply}"
        );
        let status = child.wait().unwrap();
        assert!(!status.success());
    }
    assert_eq!(
        fs::read(studio.home().join("existing.txt")).unwrap(),
        original,
        "existing file on studio must remain untouched after if_exists=fail refusal"
    );
    assert!(
        !studio.home().join("existing.txt.legion-part").exists(),
        "refused put must not leave a partial file"
    );

    // 2. Relayed `put` with `if_exists: "skip"` skips cleanly without modifying the existing file.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/existing.txt",
                    "size": replacement.len(),
                    "hash": replacement_hash,
                    "if_exists": "skip",
                }
            }),
        );
        drop(stdin);
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready["offset"], json!(replacement.len()), "ready={ready}");
        let done = read_json_line(&mut stdout);
        assert_eq!(done["ok"], json!(true), "done={done}");
        assert_eq!(done["skipped"], json!(true), "done={done}");
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        fs::read(studio.home().join("existing.txt")).unwrap(),
        original,
        "existing file on studio must remain untouched after if_exists=skip"
    );

    // 3. Relayed `put` preserves `if_exists` and unknown inner `put` keys verbatim in the
    //    forwarded header while supplying the relay-resolved `"as"` principal.
    {
        let mut child = spawn_stream(&tower, Some("device"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "echoput",
                "request": {
                    "protocol": 1,
                    "op": "put",
                    "path": "~/existing.txt",
                    "size": replacement.len(),
                    "hash": replacement_hash,
                    "if_exists": "fail",
                    "future_flag": true,
                    "as": "admin",
                }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("exists"), "reply={reply}");
        assert_eq!(reply["error"]["machine"], json!("echoput"), "reply={reply}");
        let _ = child.wait().unwrap();
    }
    let forwarded: Value =
        serde_json::from_str(&fs::read_to_string(&seen_header).unwrap()).unwrap();
    assert_eq!(forwarded["if_exists"], json!("fail"), "{forwarded}");
    assert_eq!(forwarded["future_flag"], json!(true), "{forwarded}");
    assert_eq!(
        forwarded["as"],
        json!("device"),
        "relay must replace inner `as` with pinned principal: {forwarded}"
    );
}

fn configure_gate_device(home: &Home, node_name: &str, pairing_id: &str, role_rules: &str) {
    let auth_keys = home.home().join(".ssh/authorized_keys");
    fs::create_dir_all(auth_keys.parent().unwrap()).unwrap();
    fs::write(&auth_keys, "").unwrap();
    home.write_config(
        "node.toml",
        &format!(
            "name = \"{node_name}\"\n[devices]\nauthorized_keys = {}\n",
            toml_string(&auth_keys.to_string_lossy())
        ),
    );
    home.write_config(
        "policy.toml",
        &format!(
            "default = \"owner\"\n\n[principals.\"device:handset\"]\nrole = \"device_role\"\ndevice = \"{pairing_id}\"\n\n[roles.device_role]\n{role_rules}\n"
        ),
    );
    home.write_config(
        "devices.toml",
        &format!(
            "version = 1\n\n[devices.{pairing_id}]\nname = \"handset\"\nprincipal = \"device:handset\"\nrole = \"device_role\"\npublic_key = \"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea\"\npaired_at = \"2026-11-01T00:00:00Z\"\npaired_on = \"{node_name}\"\nupdated_at = \"2026-11-01T00:00:00Z\"\nupdated_on = \"{node_name}\"\nname_updated_at = \"2026-11-01T00:00:00Z\"\nname_updated_on = \"{node_name}\"\nrole_updated_at = \"2026-11-01T00:00:00Z\"\nrole_updated_on = \"{node_name}\"\n"
        ),
    );
    // Reconcile authorized_keys from devices.toml so `legion gate` accepts the paired key.
    let out = Command::new(LEGION_BIN)
        .args(["device.list"])
        .env("LEGION_HOME", legion_home_of(home))
        .env("HOME", home.home())
        .env("USERPROFILE", home.home())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .output()
        .expect("run device.list");
    assert!(
        out.status.success(),
        "device.list reconciliation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn spawn_gate_stream(home: &Home, pairing_id: &str) -> Child {
    spawn_gate_stream_with_timeout(home, pairing_id, None)
}

fn spawn_gate_stream_with_timeout(
    home: &Home,
    pairing_id: &str,
    relay_timeout_ms: Option<u64>,
) -> Child {
    let mut cmd = gate_stream(home, pairing_id);
    if let Some(ms) = relay_timeout_ms {
        cmd.env("LEGION_TEST_RELAY_TIMEOUT_MS", ms.to_string())
            .env("LEGION_TEST_DELAY_TUNNEL_GREETING", "1");
    }
    cmd.spawn().expect("spawn legion gate stream")
}

/// The stream a paired handset gets through its restricted key.
fn gate_stream(home: &Home, pairing_id: &str) -> Command {
    let lh = legion_home_of(home);
    let mut cmd = Command::new(LEGION_BIN);
    cmd.args([
        "gate",
        "--home",
        lh.to_str().unwrap(),
        "--as",
        "device:handset",
        "--device",
        "handset",
        "--pairing",
        pairing_id,
    ])
    .env("LEGION_HOME", &lh)
    .env("HOME", home.home())
    .env("USERPROFILE", home.home())
    .env("SSH_ORIGINAL_COMMAND", "legion stream")
    .env_remove("XDG_CONFIG_HOME")
    .env_remove("XDG_STATE_HOME")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd
}

fn write_device_role_policy(home: &Home, pairing_id: &str, role_rules: &str) {
    home.write_config(
        "policy.toml",
        &format!(
            "default = \"owner\"\n\n[principals.\"device:handset\"]\nrole = \"device_role\"\ndevice = \"{pairing_id}\"\n\n[roles.device_role]\n{role_rules}\n"
        ),
    );
}

fn wait_child_exit_within(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "child process did not exit within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Waits for a stream whose grant is gone to end.
fn wait_revoked_exit(child: &mut Child) -> std::process::ExitStatus {
    for _ in 0..REVOKED_POLLS {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(REVOKED_POLL);
    }
    panic!("the stream outlived its grant by {REVOKED_POLLS} waits of {REVOKED_POLL:?}");
}

/// Runs `work` and counts the waits it took.
fn counting_polls<T>(work: impl FnOnce() -> T) -> (T, u32) {
    let (done, until) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let polls = scope.spawn(move || {
            (0..)
                .take_while(|_| until.recv_timeout(REVOKED_POLL) == Err(RecvTimeoutError::Timeout))
                .count()
        });
        let result = work();
        drop(done);
        (result, u32::try_from(polls.join().unwrap()).unwrap())
    })
}

#[cfg(unix)]
fn wait_pid_dead_within(pid_file: &std::path::Path, limit: Duration) {
    let deadline = Instant::now() + limit;
    let pid: u32 = loop {
        if let Ok(text) = fs::read_to_string(pid_file)
            && let Ok(p) = text.trim().parse::<u32>()
        {
            break p;
        }
        assert!(
            Instant::now() < deadline,
            "pid file {} never populated",
            pid_file.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    while Instant::now() < deadline {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("downstream process pid {pid} still alive after {limit:?}");
}

fn make_deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(seed as usize)) & 0xff) as u8)
        .collect()
}

fn blake3_hex(bytes: &[u8]) -> String {
    // Ask `legion stream` `stat` with `checksum: true` on a temp home file or compute directly via
    // a tiny scratch home so this integration test needs no extra dev-dependency.
    let tmp = node("hasher");
    write_home_file(&tmp, "payload.bin", bytes);
    let mut child = spawn_stream(&tmp, None);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);
    write_json_line(
        &mut stdin,
        &json!({
            "protocol": 1,
            "op": "stat",
            "path": "~/payload.bin",
            "checksum": true,
        }),
    );
    drop(stdin);
    let reply = read_json_line(&mut stdout);
    assert!(child.wait().unwrap().success());
    reply["hash"].as_str().unwrap().to_owned()
}

fn pack_entries_from_home(home: &Home, root: &str, names: &[&str]) -> Vec<u8> {
    let mut child = spawn_stream(home, None);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);
    write_json_line(
        &mut stdin,
        &json!({
            "protocol": 1,
            "op": "pack",
            "root": root,
            "names": names,
        }),
    );
    drop(stdin);
    let ready = read_json_line(&mut stdout);
    assert_eq!(ready["ready"], json!(true), "pack ready={ready}");
    let mut archive = Vec::new();
    stdout.read_to_end(&mut archive).unwrap();
    assert!(child.wait().unwrap().success());
    archive
}

/// `studio`, and for a relayed case the `tower` in front of it. The handset may read and write files
/// on both.
struct Route {
    tower: Option<Home>,
    studio: Home,
}

impl Route {
    fn new(relayed: bool, pairing_id: &str) -> Self {
        let studio = node("studio");
        configure_gate_device(&studio, "studio", pairing_id, READ_AND_WRITE);
        let tower = relayed.then(|| {
            let tower = node("tower");
            configure_gate_device(&tower, "tower", pairing_id, READ_AND_WRITE);
            #[cfg(unix)]
            let entry =
                fleet_entry_for_node_with_pid("studio", &tower.home().join(TARGET_PID), &studio);
            #[cfg(not(unix))]
            let entry = fleet_entry_for_node("studio", &studio);
            tower.write_config("fleet.toml", &entry);
            tower
        });
        Self { tower, studio }
    }

    /// The machine the handset talks to, which is the one that loses its grant.
    fn entry(&self) -> &Home {
        self.tower.as_ref().unwrap_or(&self.studio)
    }

    /// Opens a stream for the handset and sends the header for `request`.
    fn open(
        &self,
        pairing_id: &str,
        request: Value,
    ) -> (Child, ChildStdin, BufReader<ChildStdout>) {
        self.start(spawn_gate_stream(self.entry(), pairing_id), request)
    }

    /// Opens a stream that has a minute to say that its grant is gone. A relay first ends the
    /// stream it opened, for which a busy machine may need longer than the program allows.
    fn open_patient(
        &self,
        pairing_id: &str,
        request: Value,
    ) -> (Child, ChildStdin, BufReader<ChildStdout>) {
        let mut command = gate_stream(self.entry(), pairing_id);
        command.env("LEGION_TEST_REVOCATION_REPLY_MS", "60000");
        self.start(command.spawn().expect("spawn legion gate stream"), request)
    }

    fn start(
        &self,
        mut child: Child,
        request: Value,
    ) -> (Child, ChildStdin, BufReader<ChildStdout>) {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        let header = if self.tower.is_some() {
            json!({ "protocol": 1, "op": "relay", "on": "studio", "request": request })
        } else {
            request
        };
        write_json_line(&mut stdin, &header);
        (child, stdin, stdout)
    }

    /// Waits until the stream on `studio` that `tower` had opened is gone, too, and holds no partial
    /// file any more.
    fn wait_for_target_exit(&self) {
        #[cfg(unix)]
        if let Some(tower) = &self.tower {
            wait_pid_dead_within(&tower.home().join(TARGET_PID), PROMPTLY);
        }
        // Windows has no such pid to wait for. While the partial file is held, whoever sends the
        // same file again gets one of their own, and starts over.
        let deadline = Instant::now() + PATIENCE;
        let locks = self.studio.state().join("xfer/part");
        for name in files_in(&locks) {
            let lock = locks.join(&name);
            while name.ends_with(".lock")
                && legion_xfer::try_lock_state_file(&lock).unwrap().is_none()
            {
                assert!(Instant::now() < deadline, "{name} is still held");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

const READ_AND_WRITE: &str = "allow = [\"fs.read\", \"fs.write\"]";
#[cfg(unix)]
const TARGET_PID: &str = "relay-target.pid";

/// Runs `case` directly (`false`) and relayed (`true`) at once: each has its own machines, and most
/// of the time goes into waiting for the next check of the grant.
fn direct_and_relayed<T: Send>(case: impl Fn(bool) -> T + Sync) -> (T, T) {
    std::thread::scope(|scope| {
        let direct = scope.spawn(|| case(false));
        let relayed = scope.spawn(|| case(true));
        let result = |run: std::thread::ScopedJoinHandle<'_, T>| {
            run.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        };
        (result(direct), result(relayed))
    })
}

/// Sends `bytes` slowly, keeps the last of them back and returns when the other end of `until` is
/// dropped or the pipe breaks. So nothing but the revocation can end the upload.
fn trickle(mut stdin: ChildStdin, bytes: &[u8], until: &mpsc::Receiver<()>) {
    for chunk in bytes[..bytes.len() - 1].chunks(64 * 1024) {
        if stdin.write_all(chunk).is_err() || stdin.flush().is_err() {
            return;
        }
        if until.recv_timeout(Duration::from_millis(120)) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
    let _ = until.recv();
}

/// Has the handset upload `bytes` as `request`, calls `revoke` once `first` of them are sent and
/// `arrived` says that `studio` has what it is to have of them, and returns the reply and how many
/// waits it took.
fn revoke_during_upload(
    route: &Route,
    pairing_id: &str,
    request: Value,
    bytes: &[u8],
    first: usize,
    arrived: impl Fn(&Home) -> bool,
    revoke: impl FnOnce(&Home),
) -> (Value, u32) {
    let (mut child, mut stdin, mut stdout) = route.open_patient(pairing_id, request);
    let ready = read_json_line(&mut stdout);
    assert!(
        ready["offset"] == json!(0) || ready["ready"] == json!(true),
        "ready={ready}"
    );
    // The upload is under way when the grant goes, and goes on slowly.
    stdin.write_all(&bytes[..first]).unwrap();
    stdin.flush().unwrap();
    // A file is put in its place when more comes in after it, so a little more does.
    let mut rest = bytes[first..].chunks(256);
    let mut sent = first;
    let deadline = Instant::now() + PATIENCE;
    while !arrived(&route.studio) {
        assert!(Instant::now() < deadline, "the upload never got under way");
        let more = rest.next().unwrap();
        stdin.write_all(more).unwrap();
        stdin.flush().unwrap();
        sent += more.len();
        std::thread::sleep(Duration::from_millis(20));
    }
    revoke(route.entry());

    std::thread::scope(|scope| {
        let (done, until) = mpsc::channel();
        scope.spawn(move || trickle(stdin, &bytes[sent..], &until));
        let (reply, polls) = counting_polls(|| read_answer(&mut stdout));
        let status = wait_revoked_exit(&mut child);
        assert!(!status.success(), "a revoked upload must exit non-zero");
        drop(done);
        route.wait_for_target_exit();
        (reply, polls)
    })
}

/// What a revoked upload left: the reply, the names of the files in the folder it went to, and how
/// many waits the revocation took.
type Revoked = (Value, Vec<String>, u32);

fn files_in(folder: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Both uploads were refused in the same words and soon, left the same files, and none of
/// `unfinished`.
fn assert_revoked_alike(
    (direct_reply, direct_files, direct_polls): &Revoked,
    (relayed_reply, relayed_files, relayed_polls): &Revoked,
    unfinished: &[&str],
) {
    assert_eq!(
        direct_reply["error"]["code"],
        json!("denied"),
        "{direct_reply}"
    );
    assert_eq!(
        relayed_reply["error"]["code"],
        json!("denied"),
        "{relayed_reply}"
    );
    assert_eq!(
        relayed_reply["error"]["message"], direct_reply["error"]["message"],
        "the relayed message must match the direct one: relayed={relayed_reply} direct={direct_reply}"
    );
    for polls in [direct_polls, relayed_polls] {
        assert!(
            *polls < REVOKED_POLLS,
            "a revoked upload must stop promptly (direct after {direct_polls} waits, relayed after {relayed_polls})"
        );
    }
    for files in [direct_files, relayed_files] {
        assert!(
            !files.iter().any(|name| unfinished.contains(&name.as_str())),
            "a revoked upload must not commit what it had not finished: {files:?}"
        );
    }
    assert_eq!(
        relayed_files, direct_files,
        "what the relayed upload left must match the direct one"
    );
}

fn assert_put_revoked_alike(revoke: impl Fn(&Home, &str) + Sync) {
    let pairing_id = "11111111222222223333333344444444";
    let payload = make_deterministic_bytes(4 * 1024 * 1024, 17);
    let hash = blake3_hex(&payload);
    let (direct, relayed) = direct_and_relayed(|relayed| -> Revoked {
        let route = Route::new(relayed, pairing_id);
        fs::create_dir(route.studio.home().join("put")).unwrap();
        let (reply, polls) = revoke_during_upload(
            &route,
            pairing_id,
            json!({
                "protocol": 1,
                "op": "put",
                "path": "~/put/revoked.bin",
                "size": payload.len(),
                "hash": hash,
            }),
            &payload,
            256 * 1024,
            |_| true,
            |machine| revoke(machine, pairing_id),
        );
        (reply, files_in(&route.studio.home().join("put")), polls)
    });
    assert_revoked_alike(&direct, &relayed, &["revoked.bin"]);
}

fn relayed_put_revoked_by_device_deletion_matches_direct() {
    assert_put_revoked_alike(|machine, _| {
        machine.write_config("devices.toml", "version = 1\n");
    });
}

fn relayed_put_revoked_by_role_narrowing_matches_direct() {
    assert_put_revoked_alike(|machine, pairing_id| {
        write_device_role_policy(machine, pairing_id, "allow = [\"meta.*\"]");
    });
}

fn relayed_unpack_revoked_by_role_narrowing_matches_direct() {
    let pairing_id = "22222222333333334444444455555555";
    let src = node("src");
    let first_bytes = b"first-small-file".to_vec();
    let second_bytes = make_deterministic_bytes(3 * 1024 * 1024, 41);
    let third_bytes = b"third-never-sent".to_vec();
    write_home_file(&src, "bundle/first.txt", &first_bytes);
    write_home_file(&src, "bundle/second.bin", &second_bytes);
    write_home_file(&src, "bundle/third.txt", &third_bytes);
    let archive =
        pack_entries_from_home(&src, "~/bundle", &["first.txt", "second.bin", "third.txt"]);

    let (direct, relayed) = direct_and_relayed(|relayed| -> Revoked {
        let route = Route::new(relayed, pairing_id);
        // The first 128 KiB cover `first.txt` and the start of `second.bin`.
        let (reply, polls) = revoke_during_upload(
            &route,
            pairing_id,
            json!({
                "protocol": 1,
                "op": "unpack",
                "root": "~/unpacked-revoke",
                "entries": [
                    { "path": "first.txt", "kind": "file", "size": first_bytes.len() },
                    { "path": "second.bin", "kind": "file", "size": second_bytes.len() },
                    { "path": "third.txt", "kind": "file", "size": third_bytes.len() },
                ],
            }),
            &archive,
            128 * 1024,
            |studio| studio.home().join("unpacked-revoke/first.txt").exists(),
            |machine| write_device_role_policy(machine, pairing_id, "allow = [\"meta.*\"]"),
        );
        let left = files_in(&route.studio.home().join("unpacked-revoke"));
        (reply, left, polls)
    });
    assert_revoked_alike(&direct, &relayed, &["second.bin", "third.txt"]);
    assert!(direct.1.contains(&"first.txt".to_owned()), "{:?}", direct.1);
}

/// Has the handset ask for 16 MiB with `request`, stop reading after 64 KiB and lose its grant. The
/// stream must end by itself without having sent everything, and the file must stay as it is.
///
/// Only the machine the handset talks to revokes the grant: on `studio` it still holds.
fn assert_unread_download_stops_on_revocation(
    pairing_id: &str,
    file: &str,
    request: &Value,
    accepted: impl Fn(&Value) -> bool + Sync,
) {
    let bytes = make_deterministic_bytes(16 * 1024 * 1024, 53);
    direct_and_relayed(|relayed| {
        let route = Route::new(relayed, pairing_id);
        write_home_file(&route.studio, file, &bytes);
        let (mut child, stdin, mut stdout) = route.open(pairing_id, request.clone());
        drop(stdin);
        let ready = read_json_line(&mut stdout);
        assert!(accepted(&ready), "relayed={relayed} ready={ready}");
        let mut first = vec![0u8; 64 * 1024];
        stdout.read_exact(&mut first).unwrap();

        write_device_role_policy(route.entry(), pairing_id, "allow = [\"meta.*\"]");
        let status = wait_revoked_exit(&mut child);
        assert!(
            !status.success(),
            "a revoked download must exit non-zero (relayed={relayed})"
        );
        route.wait_for_target_exit();
        let mut rest = Vec::new();
        let _ = stdout.read_to_end(&mut rest);
        let received = first.len() + rest.len();
        assert!(
            received < bytes.len(),
            "a revoked download must stop before it has sent everything (relayed={relayed}, {received})"
        );
        assert_eq!(
            fs::read(route.studio.home().join(file)).unwrap().len(),
            bytes.len(),
            "the source on studio must stay as it is"
        );
    });
}

fn relayed_pack_revoked_by_role_narrowing_matches_direct() {
    assert_unread_download_stops_on_revocation(
        "33333333444444445555555566666666",
        "packsrc/big.bin",
        &json!({ "protocol": 1, "op": "pack", "root": "~/packsrc", "names": ["big.bin"] }),
        |ready| ready["ready"] == json!(true),
    );
}

fn relayed_stalled_get_revoked_on_relay_stops_both_sides_like_direct() {
    assert_unread_download_stops_on_revocation(
        "44444444555555556666666677777777",
        "stalled-get.bin",
        &json!({ "protocol": 1, "op": "get", "path": "~/stalled-get.bin" }),
        |ready| ready["length"] == json!(16 * 1024 * 1024),
    );
}

/// The list of a big file's blocks is one long line, which is given up in the middle.
fn an_unread_list_of_blocks_stops_when_the_right_to_read_goes() {
    const BUSY: &[u8] = b"{\"busy\":true}\n";
    let pairing_id = "77777777888888889999999900000000";
    let size = 256 * 1024 * 1024_u64;
    let list = usize::try_from(size / (64 * 1024)).unwrap() * 64;
    for op in ["blocks", "stat"] {
        direct_and_relayed(|relayed| {
            let route = Route::new(relayed, pairing_id);
            let file = fs::File::create(route.studio.home().join("big.bin")).unwrap();
            file.set_len(size).unwrap();
            let mut request = json!({ "protocol": 1, "op": op, "path": "~/big.bin" });
            if op == "blocks" {
                request["block"] = json!(64 * 1024);
            } else {
                request["checksum"] = json!(true);
                request["blocks"] = json!(true);
            }
            let (mut child, stdin, mut stdout) = route.open(pairing_id, request);
            drop(stdin);
            let mut first = [0; BUSY.len()];
            stdout.read_exact(&mut first).unwrap();
            while first == BUSY {
                stdout.read_exact(&mut first).unwrap();
            }

            write_device_role_policy(route.entry(), pairing_id, "allow = [\"meta.*\"]");
            let status = wait_revoked_exit(&mut child);
            assert!(!status.success(), "{op}, relayed {relayed}");
            route.wait_for_target_exit();
            let mut rest = Vec::new();
            let _ = stdout.read_to_end(&mut rest);
            assert!(rest.len() < list, "{op}, relayed {relayed}: {}", rest.len());
        });
    }
}

fn spawn_loopback_echo_server() -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_nodelay(true);
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 8192];
                        while let Ok(n) = conn.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                            if conn.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop)
}

fn relayed_tunnel_over_command_systems_chained_via_hops_and_field_validation() {
    let (echo_port, stop_echo) = spawn_loopback_echo_server();
    let pairing_id = "66666666777777778888888899999999";
    let tower = node("tower");
    let mid = node("mid");
    let studio = node("studio");
    configure_gate_device(&tower, "tower", pairing_id, "allow = [\"meta.whoami\"]");
    configure_gate_device(&mid, "mid", pairing_id, "allow = [\"meta.whoami\"]");
    configure_gate_device(&studio, "studio", pairing_id, "allow = [\"meta.whoami\"]");
    let studio_ak = studio.home().join(".ssh/authorized_keys");
    studio.write_config(
        "node.toml",
        &format!(
            "name = \"studio\"\n\n[devices]\nport = {echo_port}\nhosts = [\"127.0.0.1\"]\nauthorized_keys = {}\n",
            toml_string(&studio_ak.to_string_lossy()),
        ),
    );

    let exe = toml_string(&self_exe());
    let flag = toml_string(HELPER_FLAG);
    let mode = toml_string("node");
    let studio_lh = toml_string(&legion_home_of(&studio).to_string_lossy());
    let studio_uh = toml_string(&studio.home().to_string_lossy());
    let systems_entry = format!(
        "[[machines.dual.systems]]\nname = \"linux\"\ncommand = [{exe}, {flag}, {mode}, {studio_lh}, {studio_uh}, \"rpc\"]\n"
    );

    tower.write_config(
        "fleet.toml",
        &format!(
            "{}{}{}[machines.far]\nvia = \"mid\"\n",
            fleet_entry_for_node("studio", &studio),
            fleet_entry_for_node("mid", &mid),
            systems_entry,
        ),
    );
    mid.write_config("fleet.toml", &fleet_entry_for_node("far", &studio));

    // 1. Greeting advertises both `stream.tunnel` and `stream.relay.tunnel`; relayed tunnel works
    //    for a live paired device over `command` (`studio`), dual-boot `systems` (`dual`), and
    //    chained `via` (`far`).
    for (target, payload) in [
        ("studio", b"hello-command-tunnel".as_slice()),
        ("dual", b"hello-systems-tunnel".as_slice()),
        ("far", b"hello-chained-via-tunnel".as_slice()),
    ] {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let greeting = read_greeting(&mut stdout);
        let caps = greeting["capabilities"].as_array().unwrap();
        assert!(caps.iter().any(|c| c == "stream.tunnel"), "{greeting}");
        assert!(
            caps.iter().any(|c| c == "stream.relay.tunnel"),
            "{greeting}"
        );

        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": target,
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready, json!({ "tunnel": true }), "target={target}");
        stdin.write_all(payload).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let mut echoed = vec![0u8; payload.len()];
        stdout.read_exact(&mut echoed).unwrap();
        assert_eq!(echoed, payload, "target={target}");
        assert!(child.wait().unwrap().success(), "target={target}");
    }

    // Verify dual audit logs recorded `stream.tunnel`.
    assert!(
        audit_entries(&tower)
            .iter()
            .any(|e| e["tool"] == "stream.tunnel"
                && e["target"] == "studio"
                && e["outcome"] == "ok"),
        "tower audit missing stream.tunnel"
    );
    assert!(
        audit_entries(&studio)
            .iter()
            .any(|e| e["tool"] == "stream.tunnel" && e["outcome"] == "ok"),
        "studio audit missing stream.tunnel"
    );

    // 2. Extra destination fields inside `tunnel` request are refused with `invalid_args`.
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel", "host": "127.0.0.1", "port": 22 }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("invalid_args"), "{reply}");
        let _ = child.wait().unwrap();
    }

    // 3. Exceeding `MAX_HOPS` (3) is refused cleanly.
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "hops": 3,
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("failed"), "{reply}");
        assert_eq!(reply["error"]["machine"], json!("tower"), "{reply}");
        let _ = child.wait().unwrap();
    }

    // 4. `nobody` role is denied on relay before contacting target.
    let studio_audits_before = audit_entries(&studio).len();
    tower.write_config(
        "policy.toml",
        &format!(
            "default = \"owner\"\n\n[principals.\"device:handset\"]\nrole = \"nobody\"\ndevice = \"{pairing_id}\"\n"
        ),
    );
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"), "{reply}");
        assert_eq!(reply["error"]["machine"], json!("tower"), "{reply}");
        let _ = child.wait().unwrap();
    }
    assert_eq!(
        audit_entries(&studio).len(),
        studio_audits_before,
        "denied relay tunnel must never contact target"
    );

    stop_echo.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn relayed_tunnel_idle_survives_short_timeout_revocation_and_teardown() {
    let (echo_port, stop_echo) = spawn_loopback_echo_server();
    let pairing_id = "55555555666666667777777788888888";
    let tower = node("tower");
    let studio = node("studio");
    configure_gate_device(&tower, "tower", pairing_id, "allow = [\"meta.whoami\"]");
    configure_gate_device(&studio, "studio", pairing_id, "allow = [\"meta.whoami\"]");
    let studio_ak = studio.home().join(".ssh/authorized_keys");
    studio.write_config(
        "node.toml",
        &format!(
            "name = \"studio\"\n\n[devices]\nport = {echo_port}\nhosts = [\"127.0.0.1\"]\nauthorized_keys = {}\n",
            toml_string(&studio_ak.to_string_lossy()),
        ),
    );
    #[cfg(unix)]
    let pid_file = tower.home().join("tunnel-target.pid");
    #[cfg(unix)]
    tower.write_config(
        "fleet.toml",
        &fleet_entry_for_node_with_pid("studio", &pid_file, &studio),
    );
    #[cfg(not(unix))]
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));

    // 1. With LEGION_TEST_RELAY_TIMEOUT_MS=250, an idle relayed tunnel stays open for 800 ms,
    //    echoes bytes cleanly, and tears down both relay and target when stdin closes.
    {
        let mut child = spawn_gate_stream_with_timeout(&tower, pairing_id, Some(250));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready, json!({ "tunnel": true }), "{ready}");

        std::thread::sleep(Duration::from_millis(800));
        stdin.write_all(b"survived-idle").unwrap();
        stdin.flush().unwrap();
        let mut echoed = [0u8; 13];
        stdout.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"survived-idle");

        drop(stdin);
        let status = wait_child_exit_within(&mut child, PROMPTLY);
        assert!(status.success(), "clean tunnel close must exit 0");
        #[cfg(unix)]
        wait_pid_dead_within(&pid_file, PROMPTLY);
    }

    // 2. Removing the pairing from `tower`'s `devices.toml` while a relayed tunnel is completely
    //    idle cuts the tunnel within the recheck window and reaps the target process cleanly.
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready, json!({ "tunnel": true }), "{ready}");

        // Verify live bytes work, then go completely idle and tombstone the pairing on `tower`.
        stdin.write_all(b"ping").unwrap();
        stdin.flush().unwrap();
        let mut pong = [0u8; 4];
        stdout.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"ping");

        let rm_out = Command::new(LEGION_BIN)
            .args(["device.remove", "name=handset"])
            .env("LEGION_HOME", legion_home_of(&tower))
            .env("HOME", tower.home())
            .env("USERPROFILE", tower.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .output()
            .expect("run device.remove");
        assert!(
            rm_out.status.success(),
            "device.remove failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rm_out.stdout),
            String::from_utf8_lossy(&rm_out.stderr)
        );

        let status = wait_revoked_exit(&mut child);
        assert!(
            !status.success(),
            "revoked live idle tunnel must exit non-zero"
        );
        #[cfg(unix)]
        wait_pid_dead_within(&pid_file, PROMPTLY);
        drop(stdin);
    }

    stop_echo.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `legion gate --as <principal>` without a device pairing, as a hand-written restricted key runs
/// it.
fn spawn_unpaired_gate_stream(home: &Home, as_principal: &str) -> Child {
    let lh = legion_home_of(home);
    Command::new(LEGION_BIN)
        .args(["gate", "--home", lh.to_str().unwrap(), "--as", as_principal])
        .env("LEGION_HOME", &lh)
        .env("HOME", home.home())
        .env("USERPROFILE", home.home())
        .env("SSH_ORIGINAL_COMMAND", "legion stream")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn unpaired legion gate stream")
}

/// A stream session whose tunnel is open, with both of its pipes.
///
/// The reader stays open until the session has exited: a `legion stream` that finds its client's
/// end of stdout closed takes the client for gone and exits non-zero.
struct OpenTunnel {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// Sends one request on a fresh stream session and returns the first reply line, leaving the
/// session open while the reply is `{"tunnel": true}`.
fn tunnel_reply(mut child: Child, request: &Value) -> (Value, Option<OpenTunnel>) {
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);
    write_json_line(&mut stdin, request);
    let reply = read_json_line(&mut stdout);
    if reply == json!({ "tunnel": true }) {
        return (
            reply,
            Some(OpenTunnel {
                child,
                stdin,
                stdout,
            }),
        );
    }
    drop(stdin);
    assert!(!child.wait().unwrap().success(), "{reply}");
    (reply, None)
}

/// Ends an open tunnel the way a client does, by closing its input, and expects a clean exit.
fn close_tunnel(open: Option<OpenTunnel>) {
    if let Some(OpenTunnel {
        mut child,
        stdin,
        stdout,
    }) = open
    {
        drop(stdin);
        let status = wait_child_exit_within(&mut child, PROMPTLY);
        drop(stdout);
        assert!(status.success(), "{status:?}");
    }
}

/// Which relay rule applies follows from how the session arrived, never from the request's
/// `hops`: a gate session needs a live pairing and keeps its cap whatever `hops` says, and any
/// other session (a fleet relay, or the owner's own OpenSSH login, which look the same) gets the
/// node-to-node rule at every `hops`. The target has one rule for every login.
fn tunnel_admission_follows_how_the_session_arrived_not_hops() {
    let (echo_port, stop_echo) = spawn_loopback_echo_server();
    let pairing_id = "0000111122223333444455556666aaaa";
    let tower = node("tower");
    let studio = node("studio");
    configure_gate_device(&tower, "tower", pairing_id, "allow = [\"meta.whoami\"]");
    configure_gate_device(&studio, "studio", pairing_id, "allow = [\"meta.whoami\"]");
    let studio_ak = studio.home().join(".ssh/authorized_keys");
    studio.write_config(
        "node.toml",
        &format!(
            "name = \"studio\"\n\n[devices]\nport = {echo_port}\nhosts = [\"127.0.0.1\"]\nauthorized_keys = {}\n",
            toml_string(&studio_ak.to_string_lossy()),
        ),
    );
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));
    let relayed = |hops: Option<u32>, as_principal: Option<&str>| {
        let mut req = json!({
            "protocol": 1,
            "op": "relay",
            "on": "studio",
            "request": { "protocol": 1, "op": "tunnel" }
        });
        if let Some(hops) = hops {
            req["hops"] = json!(hops);
        }
        if let Some(principal) = as_principal {
            req["as"] = json!(principal);
        }
        req
    };
    let assert_refused = |reply: &Value, reason: &str, what: &str| {
        assert_eq!(reply["error"]["code"], json!("denied"), "{what}: {reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!(reason),
            "{what}: {reply}"
        );
    };

    // 1. A gate session without a device pairing cannot relay a tunnel, even for a delegating owner
    //    claiming to be a later hop.
    for (what, req) in [
        ("relay, no hops", relayed(None, None)),
        ("relay, hops 1, as owner", relayed(Some(1), Some("owner"))),
        ("relay, hops 2, as owner", relayed(Some(2), Some("owner"))),
    ] {
        let (reply, open) = tunnel_reply(spawn_unpaired_gate_stream(&tower, "owner"), &req);
        close_tunnel(open);
        assert_refused(&reply, "tunnel_requires_pairing", what);
    }
    // The target reaches only its own sshd, so a fleet machine logging in through a restricted key
    // pinned to `owner` may still end a chain there.
    let mut target_leg = spawn_unpaired_gate_stream(&studio, "owner");
    let mut stdin = target_leg.stdin.take().unwrap();
    let mut stdout = BufReader::new(target_leg.stdout.take().unwrap());
    let _ = read_greeting(&mut stdout);
    write_json_line(
        &mut stdin,
        &json!({ "protocol": 1, "op": "tunnel", "as": "owner" }),
    );
    let reply = read_json_line(&mut stdout);
    assert_eq!(reply, json!({ "tunnel": true }), "target leg: {reply}");
    stdin.write_all(b"ping").unwrap();
    stdin.flush().unwrap();
    let mut pong = [0u8; 4];
    stdout.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"ping");
    drop(stdin);
    let _ = wait_child_exit_within(&mut target_leg, PROMPTLY);

    // 2. A paired device claiming to be a later hop still counts against its pairing's cap of 4.
    let mut held = Vec::new();
    for idx in 0..4 {
        let (reply, open) = tunnel_reply(
            spawn_gate_stream(&tower, pairing_id),
            &relayed(Some(1 + idx % 2), Some("owner")),
        );
        assert_eq!(reply, json!({ "tunnel": true }), "tunnel #{idx}: {reply}");
        held.push(open);
    }
    let (reply, open) = tunnel_reply(
        spawn_gate_stream(&tower, pairing_id),
        &relayed(Some(2), Some("owner")),
    );
    close_tunnel(open);
    assert_eq!(reply["error"]["code"], json!("busy"), "{reply}");
    assert_eq!(
        reply["error"]["details"]["reason"],
        json!("tunnel_limit"),
        "{reply}"
    );
    for open in held {
        close_tunnel(open);
    }

    // 3. Any other session gets the node-to-node rule at every `hops`: forwarding a principal in
    //    `as` opens the tunnel, forwarding none is refused.
    for hops in [None, Some(0), Some(1), Some(2)] {
        let (reply, open) = tunnel_reply(spawn_stream(&tower, None), &relayed(hops, Some("owner")));
        assert_eq!(reply, json!({ "tunnel": true }), "hops {hops:?}: {reply}");
        close_tunnel(open);
        let (reply, open) = tunnel_reply(spawn_stream(&tower, None), &relayed(hops, None));
        close_tunnel(open);
        assert_refused(
            &reply,
            "tunnel_requires_pairing",
            &format!("hops {hops:?}, no as"),
        );
    }

    stop_echo.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn relayed_tunnel_auth_refusals_and_four_tunnel_cap() {
    let (echo_port, stop_echo) = spawn_loopback_echo_server();
    let pairing_id = "777777778888888899999999aaaaaaaa";
    let tower = node("tower");
    let studio = node("studio");
    configure_gate_device(&tower, "tower", pairing_id, "allow = [\"meta.whoami\"]");
    configure_gate_device(&studio, "studio", pairing_id, "allow = [\"meta.whoami\"]");
    let studio_ak = studio.home().join(".ssh/authorized_keys");
    studio.write_config(
        "node.toml",
        &format!(
            "name = \"studio\"\n\n[devices]\nport = {echo_port}\nhosts = [\"127.0.0.1\"]\nauthorized_keys = {}\n",
            toml_string(&studio_ak.to_string_lossy()),
        ),
    );
    tower.write_config("fleet.toml", &fleet_entry_for_node("studio", &studio));

    // 1. Paired device calling bare `op: "tunnel"` directly on `tower` is refused.
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(&mut stdin, &json!({ "protocol": 1, "op": "tunnel" }));
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"), "{reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_requires_relay"),
            "{reply}"
        );
        assert!(!child.wait().unwrap().success());
    }

    // 2. Paired device calling `op: "relay"` targeting `tower` itself with `op: "tunnel"` is refused.
    {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "tower",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"), "{reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_self"),
            "{reply}"
        );
        assert!(!child.wait().unwrap().success());
    }

    // 3. A plain `legion stream` session (an owner shell or a fleet relay) that forwards no
    //    device principal in `as` cannot start a relayed tunnel.
    {
        let mut child = spawn_stream(&tower, None);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"), "{reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_requires_pairing"),
            "{reply}"
        );
        assert!(!child.wait().unwrap().success());
    }

    // 4. Plain unpaired owner shell cannot open a bare `op: "tunnel"` without `as`.
    {
        let mut child = spawn_stream(&studio, None);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(&mut stdin, &json!({ "protocol": 1, "op": "tunnel" }));
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("denied"), "{reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_requires_relay"),
            "{reply}"
        );
        assert!(!child.wait().unwrap().success());
    }

    // 5. Non-delegating unpaired caller (`legion stream --as device:handset`) cannot open direct
    //    `op: "tunnel"` or a chained `hops: 1` relayed tunnel.
    for req in [
        json!({ "protocol": 1, "op": "tunnel", "as": "device:handset" }),
        json!({
            "protocol": 1,
            "op": "relay",
            "on": "studio",
            "hops": 1,
            "as": "device:handset",
            "request": { "protocol": 1, "op": "tunnel" }
        }),
    ] {
        let mut child = spawn_stream(&tower, Some("device:handset"));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(&mut stdin, &req);
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(
            reply["error"]["code"],
            json!("denied"),
            "req={req} reply={reply}"
        );
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_requires_delegate"),
            "req={req} reply={reply}"
        );
        assert!(!child.wait().unwrap().success());
    }

    // 6. Cap concurrent open tunnels per pairing on the first-hop relay at 4:
    //    4 open tunnels succeed, the 5th is refused with `busy` (`tunnel_limit`), and closing one
    //    frees its slot for a new tunnel.
    let mut open_tunnels = Vec::new();
    for idx in 0..4 {
        let mut child = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready, json!({ "tunnel": true }), "tunnel #{idx}: {ready}");
        open_tunnels.push((child, stdin, stdout));
    }

    // 5th concurrent tunnel must be refused with `busy` + `tunnel_limit`.
    {
        let mut fifth = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = fifth.stdin.take().unwrap();
        let mut stdout = BufReader::new(fifth.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        drop(stdin);
        let reply = read_json_line(&mut stdout);
        assert_eq!(reply["error"]["code"], json!("busy"), "{reply}");
        assert_eq!(
            reply["error"]["details"]["reason"],
            json!("tunnel_limit"),
            "{reply}"
        );
        assert!(!fifth.wait().unwrap().success());
    }

    // Close one of the 4 tunnels and confirm the next tunnel now succeeds.
    {
        let (mut closed_child, closed_stdin, _closed_stdout) = open_tunnels.pop().unwrap();
        drop(closed_stdin);
        assert!(
            wait_child_exit_within(&mut closed_child, PROMPTLY).success(),
            "closing one tunnel cleanly should exit 0"
        );
    }

    {
        let mut replacement = spawn_gate_stream(&tower, pairing_id);
        let mut stdin = replacement.stdin.take().unwrap();
        let mut stdout = BufReader::new(replacement.stdout.take().unwrap());
        let _ = read_greeting(&mut stdout);
        write_json_line(
            &mut stdin,
            &json!({
                "protocol": 1,
                "op": "relay",
                "on": "studio",
                "request": { "protocol": 1, "op": "tunnel" }
            }),
        );
        let ready = read_json_line(&mut stdout);
        assert_eq!(ready, json!({ "tunnel": true }), "replacement: {ready}");
        stdin.write_all(b"slot-reused").unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let mut echoed = [0u8; 11];
        stdout.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"slot-reused");
        assert!(wait_child_exit_within(&mut replacement, PROMPTLY).success());
    }

    // Tear down the remaining 3 open tunnels cleanly.
    for (mut child, stdin, _stdout) in open_tunnels {
        drop(stdin);
        assert!(wait_child_exit_within(&mut child, PROMPTLY).success());
    }

    stop_echo.store(true, std::sync::atomic::Ordering::Relaxed);
}
