//! `fs.transfer`, `legion cp`, `legion stream` and `legion gate` end to end: the built `legion`
//! binary as the node a test talks to and as the second and third nodes it reaches over the
//! `command` connector, each with its own `LEGION_HOME`. The test binary also runs itself as the
//! connector, which lets it cut a stream, slow it down or print a banner before it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use common::{Caller, Home, PATIENCE, Run};
use legion_net::{RemoteOs, Subcommand, remote_command};
use serde_json::{Value, json};

const LEGION_BIN: &str = env!("CARGO_BIN_EXE_legion");
const HELPER_FLAG: &str = "--transfer-helper";

type Test = (&'static str, fn());

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(HELPER_FLAG) {
        return helper(&args[1..]);
    }
    let tests: &[Test] = &[
        (
            "files_go_every_way_and_land_inside_a_directory",
            files_go_every_way_and_land_inside_a_directory,
        ),
        (
            "a_tree_arrives_whole_and_a_second_run_sends_nothing",
            a_tree_arrives_whole_and_a_second_run_sends_nothing,
        ),
        (
            "delete_checksum_and_exclude_decide_what_changes",
            delete_checksum_and_exclude_decide_what_changes,
        ),
        (
            "a_copy_never_removes_or_replaces_a_part_of_its_own_source",
            a_copy_never_removes_or_replaces_a_part_of_its_own_source,
        ),
        (
            "a_copy_beside_or_inside_its_source_goes_on_where_nothing_of_it_is_lost",
            a_copy_beside_or_inside_its_source_goes_on_where_nothing_of_it_is_lost,
        ),
        (
            "a_second_name_of_the_machine_does_not_hide_that_a_copy_hits_its_source",
            a_second_name_of_the_machine_does_not_hide_that_a_copy_hits_its_source,
        ),
        ("a_dry_run_changes_nothing", a_dry_run_changes_nothing),
        (
            "an_interrupted_file_resumes_where_it_stopped",
            an_interrupted_file_resumes_where_it_stopped,
        ),
        (
            "only_the_changed_blocks_of_a_big_file_are_sent",
            only_the_changed_blocks_of_a_big_file_are_sent,
        ),
        (
            "only_the_changed_blocks_of_big_files_in_a_tree_are_sent",
            only_the_changed_blocks_of_big_files_in_a_tree_are_sent,
        ),
        #[cfg(unix)]
        (
            "changed_blocks_in_a_tree_never_go_through_a_link",
            changed_blocks_in_a_tree_never_go_through_a_link,
        ),
        #[cfg(unix)]
        (
            "a_file_of_a_tree_that_becomes_a_link_is_not_followed",
            a_file_of_a_tree_that_becomes_a_link_is_not_followed,
        ),
        #[cfg(unix)]
        (
            "a_tree_whose_name_ends_in_a_backslash_is_not_taken_for_another",
            a_tree_whose_name_ends_in_a_backslash_is_not_taken_for_another,
        ),
        (
            "a_tree_of_many_files_sends_only_their_changed_blocks",
            a_tree_of_many_files_sends_only_their_changed_blocks,
        ),
        (
            "a_tree_is_packed_where_its_first_files_cannot_be_compared",
            a_tree_is_packed_where_its_first_files_cannot_be_compared,
        ),
        (
            "a_tree_is_whole_where_its_changed_blocks_take_too_long",
            a_tree_is_whole_where_its_changed_blocks_take_too_long,
        ),
        (
            "a_tree_is_whole_where_an_end_says_that_a_file_did_not_arrive",
            a_tree_is_whole_where_an_end_says_that_a_file_did_not_arrive,
        ),
        (
            "files_of_a_tree_that_did_arrive_still_count_when_another_did_not",
            files_of_a_tree_that_did_arrive_still_count_when_another_did_not,
        ),
        (
            "a_file_only_counts_as_sent_when_it_arrived_as_it_was_listed",
            a_file_only_counts_as_sent_when_it_arrived_as_it_was_listed,
        ),
        (
            "files_of_a_tree_that_share_nothing_are_soon_no_longer_compared",
            files_of_a_tree_that_share_nothing_are_soon_no_longer_compared,
        ),
        (
            "a_deleted_file_takes_its_partial_file_along",
            a_deleted_file_takes_its_partial_file_along,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "a_moved_tree_sends_changed_blocks_and_removes_what_arrived",
            a_moved_tree_sends_changed_blocks_and_removes_what_arrived,
        ),
        (
            "a_big_file_is_sent_whole_where_its_blocks_cannot_be_used",
            a_big_file_is_sent_whole_where_its_blocks_cannot_be_used,
        ),
        (
            "changed_blocks_are_never_taken_on_a_peers_word",
            changed_blocks_are_never_taken_on_a_peers_word,
        ),
        (
            "changed_blocks_are_done_without_where_a_peer_does_not_tell_them",
            changed_blocks_are_done_without_where_a_peer_does_not_tell_them,
        ),
        (
            "changed_blocks_that_do_not_get_across_are_followed_by_the_whole_file",
            changed_blocks_that_do_not_get_across_are_followed_by_the_whole_file,
        ),
        (
            "a_transfer_of_changed_blocks_that_is_stopped_does_not_start_over",
            a_transfer_of_changed_blocks_that_is_stopped_does_not_start_over,
        ),
        (
            "changed_blocks_are_never_taken_on_the_word_of_a_source",
            changed_blocks_are_never_taken_on_the_word_of_a_source,
        ),
        (
            "an_interrupted_transfer_of_changed_blocks_goes_on_with_them",
            an_interrupted_transfer_of_changed_blocks_goes_on_with_them,
        ),
        (
            "a_cancelled_transfer_leaves_nothing_half_written_under_a_final_name",
            a_cancelled_transfer_leaves_nothing_half_written_under_a_final_name,
        ),
        #[cfg(unix)]
        (
            "a_cancelled_download_leaves_the_old_file",
            a_cancelled_download_leaves_the_old_file,
        ),
        (
            "each_end_applies_its_own_policy_and_says_which_machine_refused",
            each_end_applies_its_own_policy_and_says_which_machine_refused,
        ),
        (
            "a_stream_that_fails_early_never_leaves_the_other_side_waiting",
            a_stream_that_fails_early_never_leaves_the_other_side_waiting,
        ),
        (
            "ends_are_parsed_and_unknown_machines_named",
            ends_are_parsed_and_unknown_machines_named,
        ),
        (
            "a_source_cannot_send_what_was_not_planned",
            a_source_cannot_send_what_was_not_planned,
        ),
        (
            "extra_entries_go_only_once_everything_new_has_arrived",
            extra_entries_go_only_once_everything_new_has_arrived,
        ),
        (
            "names_that_differ_only_in_case_are_held_back_where_they_would_collide",
            names_that_differ_only_in_case_are_held_back_where_they_would_collide,
        ),
        (
            "an_end_that_speaks_another_protocol_is_told_apart_from_a_banner",
            an_end_that_speaks_another_protocol_is_told_apart_from_a_banner,
        ),
        (
            "what_arrives_is_checked_and_a_file_keeps_its_time",
            what_arrives_is_checked_and_a_file_keeps_its_time,
        ),
        (
            "an_end_that_is_stopped_is_given_time_to_clean_up",
            an_end_that_is_stopped_is_given_time_to_clean_up,
        ),
        (
            "the_destination_takes_only_what_was_planned_as_it_was_planned",
            the_destination_takes_only_what_was_planned_as_it_was_planned,
        ),
        (
            "gate_serves_only_the_connectors_commands_pinned_to_its_principal",
            gate_serves_only_the_connectors_commands_pinned_to_its_principal,
        ),
        (
            "forwarding_node_authorises_and_audits_remote_stream_pipes",
            forwarding_node_authorises_and_audits_remote_stream_pipes,
        ),
        (
            "relayed_machine_refuses_transfer_with_relay_hint",
            relayed_machine_refuses_transfer_with_relay_hint,
        ),
        (
            "if_exists_decides_what_a_file_does_to_the_one_already_there",
            if_exists_decides_what_a_file_does_to_the_one_already_there,
        ),
        (
            "if_exists_decides_what_a_tree_does_to_the_files_already_there",
            if_exists_decides_what_a_tree_does_to_the_files_already_there,
        ),
        (
            "a_rename_finishes_while_another_to_the_same_name_is_still_sending",
            a_rename_finishes_while_another_to_the_same_name_is_still_sending,
        ),
        (
            "two_renames_to_one_name_at_once_take_distinct_names",
            two_renames_to_one_name_at_once_take_distinct_names,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "move_refusals_dry_run_and_kill_at_every_stage",
            move_refusals_dry_run_and_kill_at_every_stage,
        ),
        #[cfg(not(feature = "move-between-places"))]
        (
            "move_between_places_is_refused_and_unadvertised",
            move_between_places_is_refused_and_unadvertised,
        ),
        (
            "a_background_transfer_outlives_its_caller_and_its_progress_only_grows",
            a_background_transfer_outlives_its_caller_and_its_progress_only_grows,
        ),
        (
            "a_background_transfer_is_cancelled_only_by_its_owner_and_resumes",
            a_background_transfer_is_cancelled_only_by_its_owner_and_resumes,
        ),
        (
            "a_background_transfer_stays_inside_the_paths_of_its_role",
            a_background_transfer_stays_inside_the_paths_of_its_role,
        ),
        (
            "favourites_two_node_convergence_auto_push_and_hostile_peer",
            favourites_two_node_convergence_auto_push_and_hostile_peer,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "move_same_file_aliases_symlinks_hardlinks_and_case_normalization_rename",
            move_same_file_aliases_symlinks_hardlinks_and_case_normalization_rename,
        ),
        (
            "older_v1_peer_copies_work_and_new_features_are_refused",
            older_v1_peer_copies_work_and_new_features_are_refused,
        ),
        #[cfg(unix)]
        (
            "what_a_listing_does_not_name_is_not_taken_for_absent",
            what_a_listing_does_not_name_is_not_taken_for_absent,
        ),
        #[cfg(all(unix, feature = "move-between-places"))]
        (
            "a_move_by_a_link_that_gives_way_takes_only_its_source",
            a_move_by_a_link_that_gives_way_takes_only_its_source,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "a_move_into_its_source_under_a_second_name_is_refused_whatever_is_excluded",
            a_move_into_its_source_under_a_second_name_is_refused_whatever_is_excluded,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "a_background_move_needs_the_right_to_delete_the_source",
            a_background_move_needs_the_right_to_delete_the_source,
        ),
        (
            "removing_a_device_stops_its_background_transfer",
            removing_a_device_stops_its_background_transfer,
        ),
        (
            "downgrading_a_role_stops_its_background_transfer",
            downgrading_a_role_stops_its_background_transfer,
        ),
        (
            "revoking_a_role_stops_a_slow_put",
            revoking_a_role_stops_a_slow_put,
        ),
        (
            "revoking_a_role_stops_a_slow_get",
            revoking_a_role_stops_a_slow_get,
        ),
        (
            "revoking_a_role_stops_a_stalled_put",
            revoking_a_role_stops_a_stalled_put,
        ),
        (
            "a_policy_that_does_not_parse_stops_a_background_transfer",
            a_policy_that_does_not_parse_stops_a_background_transfer,
        ),
        (
            "stale_partial_restart_reports_honest_per_attempt_progress",
            stale_partial_restart_reports_honest_per_attempt_progress,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "move_tree_shared_subfolder_and_inconclusive_probe_keep_source",
            move_tree_shared_subfolder_and_inconclusive_probe_keep_source,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "a_move_into_its_own_source_under_another_name_changes_nothing",
            a_move_into_its_own_source_under_another_name_changes_nothing,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "a_move_that_cannot_be_told_from_its_source_keeps_all_of_it",
            a_move_that_cannot_be_told_from_its_source_keeps_all_of_it,
        ),
        (
            "too_many_exclude_patterns_are_refused_by_name",
            too_many_exclude_patterns_are_refused_by_name,
        ),
        (
            "both_ends_log_where_a_long_list_of_names_belongs",
            both_ends_log_where_a_long_list_of_names_belongs,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "crossing_moves_same_node_and_two_nodes_never_lose_data",
            crossing_moves_same_node_and_two_nodes_never_lose_data,
        ),
        (
            "stream_rename_privilege_and_visible_interrupted_recovery",
            stream_rename_privilege_and_visible_interrupted_recovery,
        ),
        #[cfg(feature = "move-between-places")]
        (
            "move_lock_long_hash_pinning_renewal_lost_lock_and_sigstop",
            move_lock_long_hash_pinning_renewal_lost_lock_and_sigstop,
        ),
        (
            "many_transfers_within_one_machine_at_once_never_deadlock",
            many_transfers_within_one_machine_at_once_never_deadlock,
        ),
        (
            "transfers_that_cross_between_two_machines_never_deadlock",
            transfers_that_cross_between_two_machines_never_deadlock,
        ),
    ];
    legion_testkit::main(tests, |test| test())
}

/// Before any mode of [`helper`]: the machine reports another boot than this one, so it counts as
/// another machine, although it has the same files.
const OTHER_BOOT: &str = "other-boot:";

/// The connector the nodes' `fleet.toml` names: `<mode> <legion> <legion_home> <home> [extra…]
/// <subcommand>`, the last word being `rpc` or, for a stream pipe, `stream`.
fn helper(args: &[String]) -> ExitCode {
    let (mode, rest) = args.split_first().unwrap();
    let (legion, legion_home, home) = (&rest[0], &rest[1], &rest[2]);
    let subcommand = rest.last().unwrap();
    let extra = &rest[3..rest.len() - 1];
    let mut command = Command::new(legion);
    command
        .arg(subcommand)
        .env("LEGION_HOME", legion_home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME");
    let mode = match mode.strip_prefix(OTHER_BOOT) {
        Some(mode) => {
            if subcommand == "rpc" {
                let boot = Path::new(home).join("other-boot");
                command.env("LEGION_TEST_BOOT_ID_FILE", boot);
            }
            mode
        }
        None => mode,
    };
    match mode {
        "node" => exit_of(command.status().unwrap()),
        // A node that reads its boot id from this file, and knows none when there is no such file.
        "boot" => exit_of(
            command
                .env("LEGION_TEST_BOOT_ID_FILE", &extra[0])
                .status()
                .unwrap(),
        ),
        // Prints what a login script might before the real thing starts.
        "noise" => {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "Welcome to pi!").unwrap();
            writeln!(stdout, "{{\"motd\": \"not a reply\"").unwrap();
            writeln!(stdout, "{{\"banner\": true}}").unwrap();
            stdout.flush().unwrap();
            drop(stdout);
            exit_of(command.status().unwrap())
        }
        // The first `put` stream is cut after `limit` bytes of the file, as a dropped link would.
        "cut" if subcommand == "stream" => {
            let (marker, limit) = (Path::new(&extra[0]), extra[1].parse::<u64>().unwrap());
            let mut input = BufReader::new(std::io::stdin().lock());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let sends = [&b"{\"op\":\"put\""[..], b"{\"op\":\"patch\""];
            let cut = sends.iter().any(|start| header.starts_with(start)) && !marker.exists();
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            if cut {
                fs::write(marker, b"cut").unwrap();
                let _ = std::io::copy(&mut input.take(limit), &mut child_in);
                drop(child_in);
                let _ = child.wait();
                return ExitCode::from(1);
            }
            let _ = std::io::copy(&mut input, &mut child_in);
            drop(child_in);
            exit_of(child.wait().unwrap())
        }
        // Passes a stream's input on slowly, so a test can act while it is under way.
        "slow" if subcommand == "stream" => {
            let mut input = std::io::stdin().lock();
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            let mut buf = [0u8; 16 * 1024];
            while let Ok(read) = input.read(&mut buf) {
                if read == 0 || child_in.write_all(&buf[..read]).is_err() {
                    break;
                }
                let _ = child_in.flush();
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(child_in);
            exit_of(child.wait().unwrap())
        }
        // Throttles `put` stdin or `get` stdout to ~4 KiB/s (1 KiB every 250ms) so revocation must
        // trigger via the 2-second time threshold at BOTH ends long before 4 MiB has moved.
        "very-slow" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let op = header_val["op"].as_str().unwrap_or("");
            if op == "get" {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut child_in = child.stdin.take().unwrap();
                child_in.write_all(&header).unwrap();
                drop(child_in);
                let mut child_out = BufReader::new(child.stdout.take().unwrap());
                let mut stdout = std::io::stdout().lock();
                // Forward greeting + GetReady JSON lines immediately, then throttle raw file bytes.
                for _ in 0..2 {
                    let mut line = Vec::new();
                    let n = child_out.read_until(b'\n', &mut line).unwrap();
                    if n == 0 {
                        break;
                    }
                    stdout.write_all(&line).unwrap();
                    stdout.flush().unwrap();
                }
                let mut buf = [0u8; 1024];
                while let Ok(read) = child_out.read(&mut buf) {
                    if let Ok(Some(status)) = child.try_wait()
                        && !status.success()
                    {
                        break;
                    }
                    if read == 0 || stdout.write_all(&buf[..read]).is_err() {
                        break;
                    }
                    let _ = stdout.flush();
                    std::thread::sleep(Duration::from_millis(250));
                }
                return exit_of(child.wait().unwrap());
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            let _ = child_in.flush();
            if op == "put" {
                std::thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    while let Ok(read) = input.read(&mut buf) {
                        if read == 0 || child_in.write_all(&buf[..read]).is_err() {
                            break;
                        }
                        let _ = child_in.flush();
                        std::thread::sleep(Duration::from_millis(250));
                    }
                });
            } else {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut input, &mut child_in);
                });
            }
            exit_of(child.wait().unwrap())
        }
        // Stalls a `put` stream completely (0 B/s) after forwarding `limit` bytes, keeping stdin
        // open until the child exits on its own (proving stalled-stream revocation).
        "stall-put" if subcommand == "stream" => {
            let marker = Path::new(&extra[0]).to_path_buf();
            let limit: u64 = extra[1].parse().unwrap();
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let is_put = header_val["op"].as_str() == Some("put");
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            let _ = child_in.flush();
            if is_put {
                let _ = std::io::copy(&mut (&mut input).take(limit), &mut child_in);
                let _ = child_in.flush();
                let _ = fs::write(&marker, b"stalled");
                // Hold stdin open in a background thread without sending more bytes; exit as soon
                // as the child terminates (when its 2s auth timer fires!).
                let _holder = std::thread::spawn(move || {
                    let _keep_in = child_in;
                    let _keep_stdin = input;
                    std::thread::sleep(Duration::from_secs(60));
                });
                return exit_of(child.wait().unwrap());
            }
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Simulates a case-folding filesystem where `stat` cannot tell case-sensitivity read-only
        // (omits `case_insensitive` and `parent_case_insensitive`) and both `EmptyDir` and
        // `emptydir` share the same `(file_id, parent_id)`. Proves `fs.transfer --move` asks
        // `probe_write` (`action = "behavior"`) and renames cleanly instead of assuming sensitive.
        "unknown-casefold-peer" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let op = header_val["op"].as_str().unwrap_or("");
            let mut stdout = std::io::stdout().lock();
            let hello = json!({"protocol": 1, "capabilities": ["if_exists", "lock", "move", "probe", "rename"]});
            match op {
                "stat" => {
                    writeln!(stdout, "{hello}").unwrap();
                    writeln!(
                        stdout,
                        "{}",
                        json!({
                            "kind": "dir",
                            "resolved_path": header_val["path"],
                            "file_id": {"dev": 77, "ino": 5001, "nlink": 2},
                            "parent_id": {"dev": 77, "ino": 5000, "nlink": 3},
                        })
                    )
                    .unwrap();
                    stdout.flush().unwrap();
                    return ExitCode::SUCCESS;
                }
                "probe_write" if header_val["action"].as_str() == Some("behavior") => {
                    writeln!(stdout, "{hello}").unwrap();
                    writeln!(
                        stdout,
                        "{}",
                        json!({
                            "dir": header_val["dir"],
                            "case_insensitive": true,
                            "unicode_normalizing": false,
                        })
                    )
                    .unwrap();
                    stdout.flush().unwrap();
                    return ExitCode::SUCCESS;
                }
                "rename" => {
                    writeln!(stdout, "{hello}").unwrap();
                    writeln!(stdout, "{}", json!({"ok": true})).unwrap();
                    stdout.flush().unwrap();
                    return ExitCode::SUCCESS;
                }
                "delete" if header_val["dry_run"].as_bool() == Some(true) => {
                    writeln!(stdout, "{hello}").unwrap();
                    writeln!(stdout, "{}", json!({"removed": 0})).unwrap();
                    stdout.flush().unwrap();
                    return ExitCode::SUCCESS;
                }
                _ => {}
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Makes `probe_write` (create) inject `network_fs: "nfs"` into the real stream reply so
        // moves targeting a network share treat the directory pair as inconclusive (copy completes
        // and source is kept with the network file system reason stated).
        "network-fs-peer" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let is_probe_create = header_val["op"].as_str() == Some("probe_write")
                && header_val["action"].as_str() == Some("create");
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(if is_probe_create {
                    Stdio::piped()
                } else {
                    Stdio::inherit()
                })
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            if is_probe_create {
                let mut child_out = BufReader::new(child.stdout.take().unwrap());
                let mut stdout = std::io::stdout().lock();
                let mut line = String::new();
                let mut idx = 0usize;
                while child_out.read_line(&mut line).unwrap() > 0 {
                    if idx == 1
                        && let Ok(mut reply) = serde_json::from_str::<Value>(&line)
                    {
                        reply["network_fs"] = json!("nfs");
                        writeln!(stdout, "{reply}").unwrap();
                    } else {
                        stdout.write_all(line.as_bytes()).unwrap();
                    }
                    stdout.flush().unwrap();
                    line.clear();
                    idx += 1;
                }
            }
            exit_of(child.wait().unwrap())
        }
        // Makes `probe_write` (create) inject `fs_locality: {"kind":"unknown",...}` (e.g. an
        // unverified FUSE mount like `fuse.mergerfs`) so moves treat the directory pair as
        // inconclusive instead of assuming local.
        "unknown-fs-peer" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let is_probe_create = header_val["op"].as_str() == Some("probe_write")
                && header_val["action"].as_str() == Some("create");
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(if is_probe_create {
                    Stdio::piped()
                } else {
                    Stdio::inherit()
                })
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            if is_probe_create {
                let mut child_out = BufReader::new(child.stdout.take().unwrap());
                let mut stdout = std::io::stdout().lock();
                let mut line = String::new();
                let mut idx = 0usize;
                while child_out.read_line(&mut line).unwrap() > 0 {
                    if idx == 1
                        && let Ok(mut reply) = serde_json::from_str::<Value>(&line)
                    {
                        if let Some(obj) = reply.as_object_mut() {
                            obj.remove("network_fs");
                            obj.insert(
                                "fs_locality".into(),
                                json!({
                                    "kind": "unknown",
                                    "detail": "unverified FUSE filesystem (fuse.mergerfs)"
                                }),
                            );
                        }
                        writeln!(stdout, "{reply}").unwrap();
                    } else {
                        stdout.write_all(line.as_bytes()).unwrap();
                    }
                    stdout.flush().unwrap();
                    line.clear();
                    idx += 1;
                }
            }
            exit_of(child.wait().unwrap())
        }
        // Drops a held `probe_write` connection right after sending the marker reply, before
        // answering `"confirm\n"` with `{"held":true}` (simulating a marker disappearing or the
        // peer crashing mid-probe). Move MUST treat this as inconclusive and keep the source.
        "unconfirmed-probe-peer" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let is_held_probe = header_val["op"].as_str() == Some("probe_write")
                && header_val["action"].as_str() == Some("create")
                && header_val["hold"].as_bool() == Some(true);
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(if is_held_probe {
                    Stdio::piped()
                } else {
                    Stdio::inherit()
                })
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            child_in.flush().unwrap();
            if is_held_probe {
                let mut child_out = BufReader::new(child.stdout.take().unwrap());
                let mut stdout = std::io::stdout().lock();
                // Forward greeting + ProbeReply, then immediately close the child's stdin and exit
                // without sending any ProbeConfirm line.
                for _ in 0..2 {
                    let mut line = String::new();
                    if child_out.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    stdout.write_all(line.as_bytes()).unwrap();
                    stdout.flush().unwrap();
                }
                drop(child_in);
                let _ = child.wait();
                return ExitCode::SUCCESS;
            }
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Answers no `probe_read` that names more folders than the first argument says.
        "few-probed" if subcommand == "stream" => {
            let most: usize = extra[0].parse().unwrap();
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let asked: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            if asked["op"] == "probe_read" && asked["subdirs"].as_array().unwrap().len() > most {
                println!(
                    "{}",
                    json!({"protocol": 1, "capabilities": ["if_exists", "lock", "move", "probe", "rename"]})
                );
                println!(
                    "{}",
                    json!({"error": {"code": "invalid_args", "message": "Too many folders."}})
                );
                return ExitCode::SUCCESS;
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Makes `probe_write` return `{dir: null, marker: null, exists: false}` so directory
        // distinctness cannot be proven (proving move fails safe and keeps both copies).
        "inconclusive-probe" if subcommand == "stream" => {
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            if header_val["op"].as_str() == Some("probe_write") {
                let mut stdout = std::io::stdout().lock();
                writeln!(
                    stdout,
                    "{}",
                    json!({"protocol": 1, "capabilities": ["if_exists", "lock", "move", "probe", "rename"]})
                )
                .unwrap();
                writeln!(
                    stdout,
                    "{}",
                    json!({"dir": null, "marker": null, "exists": false})
                )
                .unwrap();
                stdout.flush().unwrap();
                return ExitCode::SUCCESS;
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Cuts a specific stream op once (marker file gates it). `op_match`:
        // - "put" / "unpack": cuts after `limit` bytes of stream body.
        // - "real-delete": cuts the first non-dry-run `delete` before forwarding it.
        "cut-op" if subcommand == "stream" => {
            let marker = Path::new(&extra[0]);
            let op_match = extra[1].as_str();
            let limit: u64 = extra[2].parse().unwrap();
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let op = header_val["op"].as_str().unwrap_or("");
            let is_dry = header_val["dry_run"].as_bool().unwrap_or(false);
            let should_cut = !marker.exists()
                && match op_match {
                    "real-delete" => op == "delete" && !is_dry,
                    other => op == other,
                };
            if should_cut && limit == 0 {
                fs::write(marker, b"cut").unwrap();
                return ExitCode::from(1);
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            if should_cut {
                fs::write(marker, b"cut").unwrap();
                let _ = std::io::copy(&mut input.take(limit), &mut child_in);
                drop(child_in);
                let _ = child.wait();
                return ExitCode::from(1);
            }
            // Pump stdin in a background thread so when `child` exits (e.g. `pack`, `stat`,
            // `manifest`), the helper exits immediately and closes stdout without deadlocking.
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Counts how often it was connected to, too.
        "before-blocks" if subcommand == "stream" => {
            let mut counted = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(Path::new(home).join("connections"))
                .unwrap();
            counted.write_all(b".").unwrap();
            common::stream_before_blocks(command)
        }
        // Simulates an older v1 peer (before stream capabilities) by stripping `capabilities` from
        // the greeting line, and the real path from the answer after it, while forwarding everything
        // else unchanged.
        "legacy-v1" if subcommand == "stream" => {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            std::thread::spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let _ = std::io::copy(&mut stdin, &mut child_in);
            });
            let mut child_out = BufReader::new(child.stdout.take().unwrap());
            let mut first = Vec::new();
            let n = child_out.read_until(b'\n', &mut first).unwrap();
            let mut stdout = std::io::stdout().lock();
            if n > 0 {
                if let Ok(mut greeting) = serde_json::from_slice::<Value>(&first)
                    && let Some(obj) = greeting.as_object_mut()
                    && obj.contains_key("protocol")
                {
                    obj.remove("capabilities");
                    writeln!(stdout, "{greeting}").unwrap();
                } else {
                    stdout.write_all(&first).unwrap();
                }
                stdout.flush().unwrap();
            }
            let mut answer = Vec::new();
            child_out.read_until(b'\n', &mut answer).unwrap();
            if let Ok(mut stat) = serde_json::from_slice::<Value>(&answer)
                && let Some(obj) = stat.as_object_mut()
                && obj.remove("resolved_path").is_some()
            {
                answer = format!("{stat}\n").into_bytes();
            }
            stdout.write_all(&answer).unwrap();
            stdout.flush().unwrap();
            let _ = std::io::copy(&mut child_out, &mut stdout);
            stdout.flush().unwrap();
            exit_of(child.wait().unwrap())
        }
        // Holds a `put` stream open after forwarding `limit` bytes: touches `ready_marker` once
        // paused and waits until `release_marker` appears before forwarding the rest. Used to
        // test concurrent puts deterministically in both completion orders.
        "hold-put" if subcommand == "stream" => {
            let ready_marker = Path::new(&extra[0]);
            let release_marker = Path::new(&extra[1]);
            let limit: u64 = extra[2].parse().unwrap();
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let is_put = header_val["op"].as_str() == Some("put");
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            child_in.flush().unwrap();
            if is_put && !ready_marker.exists() {
                let _ = std::io::copy(&mut (&mut input).take(limit), &mut child_in);
                let _ = child_in.flush();
                fs::write(ready_marker, b"paused").unwrap();
                let wait_until = Instant::now() + PATIENCE;
                while !release_marker.exists() && Instant::now() < wait_until {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // Signals `lock_marker` when `lock` runs, and pauses the subsequent `stat` (after lock is
        // held) by touching `paused_marker` and waiting for `resume_marker`, so tests can
        // deterministically pause a mover with SIGSTOP after lock acquisition and before `delete`.
        "pause-after-lock" if subcommand == "stream" => {
            let lock_marker = Path::new(&extra[0]);
            let paused_marker = Path::new(&extra[1]);
            let resume_marker = Path::new(&extra[2]);
            let mut input = BufReader::new(std::io::stdin());
            let mut header = Vec::new();
            input.read_until(b'\n', &mut header).unwrap();
            let header_val: Value = serde_json::from_slice(&header).unwrap_or(Value::Null);
            let op = header_val["op"].as_str().unwrap_or("");
            if op == "lock" {
                let _ = fs::write(lock_marker, b"locked");
            } else if op == "stat" && lock_marker.exists() && !paused_marker.exists() {
                let _ = fs::write(paused_marker, b"paused");
                let wait_until = Instant::now() + Duration::from_secs(20);
                while !resume_marker.exists() && Instant::now() < wait_until {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
            let mut child_in = child.stdin.take().unwrap();
            child_in.write_all(&header).unwrap();
            child_in.flush().unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut input, &mut child_in);
            });
            exit_of(child.wait().unwrap())
        }
        // A source that does not keep to the protocol, in the way `extra[0]` names.
        "evil" if subcommand == "stream" => evil(&extra[0], Path::new(home), command),
        "cut"
        | "cut-op"
        | "slow"
        | "evil"
        | "legacy-v1"
        | "before-blocks"
        | "hold-put"
        | "network-fs-peer"
        | "unknown-fs-peer"
        | "unconfirmed-probe-peer"
        | "inconclusive-probe"
        | "few-probed"
        | "pause-after-lock" => exit_of(command.status().unwrap()),
        other => {
            eprintln!("unknown helper mode {other}");
            ExitCode::from(2)
        }
    }
}

/// Runs `legion stream` behind a source that misbehaves: it rewrites the header it passes on and
/// the replies it passes back.
fn evil(behaviour: &str, home: &Path, mut command: Command) -> ExitCode {
    let mut input = BufReader::new(std::io::stdin());
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    let mut header: Value = serde_json::from_str(&line).unwrap();
    let op = match header["op"].as_str().unwrap() {
        "stat" if header["blocks"] == true => "stat with blocks",
        op => op,
    }
    .to_owned();
    // The single file an operation is about, which can be one of a tree.
    let file = [&header["path"], &header["name"]]
        .iter()
        .filter_map(|part| part.as_str())
        .collect::<Vec<_>>()
        .join("/");
    let file = file.trim_start_matches("~/");
    match (behaviour, op.as_str()) {
        // Packs more than it was asked for: files it never listed.
        ("extra-entries", "pack") => header["names"] = json!(["readme.txt", ".env", "other.txt"]),
        ("oversized", "pack") => header["names"] = json!(["readme.txt", "big.bin"]),
        // Its file is edited in place after it was listed and before it is packed.
        ("mutate", "pack") => fs::write(home.join("export/readme.txt"), b"READ ME").unwrap(),
        // Its file grows after it was listed.
        ("grow", "pack") => {
            fs::write(home.join("export/readme.txt"), b"read me, and more").unwrap();
        }
        // Its file is listed as a file and packed as a link to somewhere else.
        #[cfg(unix)]
        ("to-symlink", "pack") => {
            let file = home.join("export/readme.txt");
            fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink("/etc/passwd", &file).unwrap();
        }
        // Leaves out one of the entries it was asked for, and does not say so.
        ("omit", "pack") => {
            let names: Vec<Value> = header["names"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|name| *name != "steady.txt")
                .cloned()
                .collect();
            header["names"] = json!(names);
        }
        // Sends every entry twice, as two archives run together.
        ("twice", "pack") => return twice(header, command),
        // An unpack that, like a real one, has a temporary file to remove once its input ends,
        // and takes a moment to do it: killed at once, it leaves the file behind.
        ("slow-cleanup", "unpack") => {
            let root = home.join(header["root"].as_str().unwrap().trim_start_matches("~/"));
            fs::create_dir_all(&root).unwrap();
            let temporary = root.join(".legion-unpack-1-0.tmp");
            fs::write(&temporary, b"half").unwrap();
            println!("{}", json!({"protocol": 1}));
            println!("{}", json!({"ready": true}));
            std::io::stdout().flush().unwrap();
            let _ = std::io::copy(&mut input, &mut std::io::sink());
            std::thread::sleep(Duration::from_millis(300));
            fs::remove_file(&temporary).unwrap();
            return ExitCode::from(1);
        }
        // The file about to be replaced is edited in place, once its blocks were compared.
        ("old-file-changes", "patch") => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(home.join(file))
                .unwrap();
            file.seek(SeekFrom::Start(5 * 1024 * 1024)).unwrap();
            file.write_all(b"somebody else's").unwrap();
        }
        // So it is here, and then the input ends before the block that is sent.
        ("old-file-changes-and-stops", "patch") => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(home.join(file))
                .unwrap();
            file.seek(SeekFrom::Start(700_000)).unwrap();
            file.write_all(b"somebody else's").unwrap();
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            writeln!(child_in, "{header}").unwrap();
            let mut replies = BufReader::new(child.stdout.take().unwrap()).lines();
            // The greeting and where to start, and for how it ended something else.
            for _ in 0..2 {
                println!("{}", replies.next().unwrap().unwrap());
            }
            input.read_exact(&mut vec![0; BLOCK]).unwrap();
            drop(child_in);
            assert!(replies.next().unwrap().unwrap().contains("error"));
            child.wait().unwrap();
            println!(
                "{}",
                json!({"error": {"code": "denied", "message": "It may not read that."}})
            );
            return ExitCode::from(1);
        }
        // Its principal loses the right to read once the blocks were compared.
        ("loses-read", "patch") => {
            fs::write(
                home.join("../legion/config/policy.toml"),
                "[principals.mover]\nrole = \"drop\"\n\n[roles.drop]\nallow = [\"effect:write\"]\n",
            )
            .unwrap();
        }
        // Its principal loses the right to write at the same moment.
        ("loses-write", "patch") => {
            fs::write(
                home.join("../legion/config/policy.toml"),
                "[principals.mover]\nrole = \"look\"\n\n[roles.look]\nallow = [\"effect:read\"]\n",
            )
            .unwrap();
        }
        // The directory of its file moves out of the tree, and leaves a link, when `behaviour` ends
        // with this operation.
        #[cfg(unix)]
        _ if file == "d/sub/f" && behaviour.strip_prefix("moves-away-at ") == Some(&op) => {
            move_away(home);
        }
        // So does the file itself.
        #[cfg(unix)]
        _ if file == "d/sub/f" && behaviour.strip_prefix("becomes-a-link-at ") == Some(&op) => {
            fs::create_dir(home.join("moved")).unwrap();
            fs::rename(home.join(file), home.join("moved/f")).unwrap();
            std::os::unix::fs::symlink(home.join("moved/f"), home.join(file)).unwrap();
        }
        // So it does here, once the file is open and before any of it arrives.
        #[cfg(unix)]
        ("moves-away-meanwhile", "put" | "patch") => {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            writeln!(child_in, "{header}").unwrap();
            let mut replies = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            while !line.contains("offset") {
                line.clear();
                replies.read_line(&mut line).unwrap();
                print!("{line}");
            }
            move_away(home);
            std::io::stdout().flush().unwrap();
            std::thread::spawn(move || std::io::copy(&mut input, &mut child_in));
            std::io::copy(&mut replies, &mut std::io::stdout()).unwrap();
            return exit_of(child.wait().unwrap());
        }
        // Keeps its old file and says so, although it was told to replace it.
        ("keeps-old-file", "put" | "patch") => {
            header["op"] = json!("put");
            header["if_exists"] = json!("skip");
            header.as_object_mut().unwrap().remove("ranges");
        }
        // Takes its file, and does not say that this went well.
        ("says-not-ok" | "says-not-ok-of-a", "put" | "patch")
            if behaviour == "says-not-ok" || header["name"] == "a" =>
        {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            writeln!(child_in, "{header}").unwrap();
            std::thread::spawn(move || std::io::copy(&mut input, &mut child_in));
            for line in BufReader::new(child.stdout.take().unwrap()).lines() {
                println!("{}", line.unwrap().replace("\"ok\":true", "\"ok\":false"));
            }
            return exit_of(child.wait().unwrap());
        }
        // Its file is another one of the same size, or a longer one, than when it was listed.
        ("edited-after-listing", "stat with blocks") if file == "d/f" => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(home.join("d/f"))
                .unwrap();
            file.write_all(b"somebody else's").unwrap();
        }
        ("grown-after-listing", "stat with blocks") if file == "d/f" => {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(home.join("d/f"))
                .unwrap();
            file.write_all(b"and more").unwrap();
        }
        // Takes what it is sent, and is then not heard of in time.
        ("patch-too-slow", "patch") => {
            println!("{}", json!({"protocol": 1, "capabilities": ["blocks"]}));
            println!("{}", json!({"offset": 0}));
            input.read_exact(&mut vec![0; BLOCK]).unwrap();
            println!(
                "{}",
                json!({"error": {"code": "timeout", "message": "It took too long."}})
            );
            return ExitCode::from(1);
        }
        // A block of its file that is to be sent is edited in place once the blocks were compared.
        ("source-changes", "get_ranges") => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(home.join(file))
                .unwrap();
            file.seek(SeekFrom::Start(5_000_000)).unwrap();
            file.write_all(b"somebody else's").unwrap();
        }
        // Knows the operation, and will not say what its blocks hold.
        ("blocks-denied", "blocks") => {
            println!("{}", json!({"protocol": 1, "capabilities": ["blocks"]}));
            println!(
                "{}",
                json!({"error": {"code": "denied", "message": "It may not read that."}})
            );
            return ExitCode::from(1);
        }
        // No list of its blocks gets across.
        ("blocks-cut-short", "stat with blocks" | "blocks") => {
            println!("{}", json!({"protocol": 1, "capabilities": ["blocks"]}));
            print!("{{\"kind\":\"file\",\"size\":1");
            return ExitCode::from(1);
        }
        // Closes without an answer, or fails the way `behaviour` ends with, as a relay would say it.
        ("blocks-closed", "stat with blocks") | ("ranges-closed", "patch" | "get_ranges") => {
            println!("{}", json!({"protocol": 1, "capabilities": ["blocks"]}));
            return ExitCode::from(1);
        }
        ("blocks-unreachable", "stat with blocks")
        | ("files-unreachable", "stat with blocks" | "stat")
        | ("patch-timeout" | "patch-cancelled", "patch")
            if file != "d" =>
        {
            let code = behaviour.rsplit('-').next().unwrap();
            println!("{}", json!({"protocol": 1, "capabilities": ["blocks"]}));
            println!(
                "{}",
                json!({"error": {"code": code, "message": "It is gone."}})
            );
            return ExitCode::from(1);
        }
        // Fails as soon as it is asked for an archive.
        ("fail-pack", "pack") => {
            let error =
                json!({"code": "failed", "message": "The disk went away.", "machine": "broken"});
            println!("{}", json!({"protocol": 1}));
            println!("{}", json!({ "error": error }));
            return ExitCode::from(1);
        }
        _ => {}
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child_in = child.stdin.take().unwrap();
    writeln!(child_in, "{header}").unwrap();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut child_in);
    });
    let mut replies = BufReader::new(child.stdout.take().unwrap());
    let mut out = std::io::stdout().lock();
    match (behaviour, op.as_str()) {
        // Lists only readme.txt, whatever is there.
        ("extra-entries" | "oversized", "manifest") => {
            let mut kept = 0;
            for line in replies.lines() {
                let mut reply: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if reply.get("protocol").is_some() {
                } else if reply.get("done").is_some() {
                    reply["entries"] = json!(kept);
                } else if reply["path"] != "readme.txt" {
                    continue;
                } else {
                    kept += 1;
                }
                writeln!(out, "{reply}").unwrap();
            }
        }
        // Speaks the protocol before this one, which did not open by saying which it speaks.
        ("old", "pack") => {
            let mut line = String::new();
            replies.read_line(&mut line).unwrap();
            std::io::copy(&mut replies, &mut out).unwrap();
        }
        // Says its file system ignores letter case, as macOS and Windows usually do.
        ("caseless", "stat") => {
            for line in replies.lines() {
                let mut reply: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if reply.get("kind").is_some() {
                    reply["case_insensitive"] = json!(true);
                }
                writeln!(out, "{reply}").unwrap();
            }
        }
        // Lies about the blocks of its file: says they are all those of `lie.bin`, leaves one out,
        // sends something that is no hash, or means another size of block.
        (
            "blocks-all-equal" | "blocks-too-few" | "blocks-garbled" | "blocks-other-size"
            | "blocks-other-file" | "blocks-denied",
            "blocks" | "stat with blocks",
        ) => {
            // `stat` lists them as well, for a file of the size asked about.
            let list = if op == "stat with blocks" {
                "blocks"
            } else {
                "hashes"
            };
            for line in replies.lines() {
                let mut reply: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if let Some(hashes) = reply[list].as_str().map(str::to_owned) {
                    match behaviour {
                        "blocks-all-equal" => {
                            reply[list] = json!(fs::read_to_string(home.join("lie.txt")).unwrap());
                        }
                        "blocks-too-few" => reply[list] = json!(hashes[64..]),
                        "blocks-garbled" => reply[list] = json!("\u{e9}".repeat(hashes.len() / 2)),
                        // These are lies `stat` has no room for, so it says nothing of blocks.
                        _ if op == "stat with blocks" => {
                            drop(reply.as_object_mut().unwrap().remove(list))
                        }
                        "blocks-other-size" => reply["block"] = json!(1),
                        _ => reply["size"] = json!(1),
                    }
                }
                writeln!(out, "{reply}").unwrap();
            }
        }
        // Stops half way through its archive and fails.
        ("truncate", "pack") => {
            let mut taken = Vec::new();
            replies.read_until(b'\n', &mut taken).unwrap();
            out.write_all(&taken).unwrap();
            let mut archive = vec![0u8; 300 * 1024];
            replies.read_exact(&mut archive).unwrap();
            out.write_all(&archive).unwrap();
            out.flush().unwrap();
            let _ = child.kill();
            let _ = child.wait();
            return ExitCode::from(1);
        }
        // Sends more than the size it announced.
        ("extra-bytes", "get") => {
            std::io::copy(&mut replies, &mut out).unwrap();
            out.write_all(b"and then some").unwrap();
        }
        _ => {
            std::io::copy(&mut replies, &mut out).unwrap();
        }
    }
    out.flush().unwrap();
    exit_of(child.wait().unwrap())
}

/// Packs the same names twice and sends one archive holding both, each entry appearing twice.
fn twice(header: Value, mut command: Command) -> ExitCode {
    let mut archives = Vec::new();
    for _ in 0..2 {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{header}").unwrap();
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        child.wait().unwrap();
        archives.push(output);
    }
    // The lines before each archive, then the archive; the first loses its closing blocks.
    let split = |output: &[u8]| {
        let mut at = 0;
        while output.get(at) == Some(&b'{') {
            at += output[at..].iter().position(|b| *b == b'\n').unwrap() + 1;
        }
        at
    };
    let (lines, first) = archives[0].split_at(split(&archives[0]));
    let mut first = first.to_vec();
    while first.len() >= 512 && first[first.len() - 512..].iter().all(|b| *b == 0) {
        first.truncate(first.len() - 512);
    }
    let second = &archives[1][split(&archives[1])..];
    let mut out = std::io::stdout().lock();
    out.write_all(lines).unwrap();
    out.write_all(&first).unwrap();
    out.write_all(second).unwrap();
    out.flush().unwrap();
    ExitCode::SUCCESS
}

/// The first reply on a stream's output, after the line that opens every stream and says which
/// protocol it speaks.
fn first_reply(stdout: &[u8]) -> Value {
    let mut lines = stdout.split(|b| *b == b'\n');
    let opening: Value = serde_json::from_slice(lines.next().unwrap()).unwrap();
    assert_eq!(opening["protocol"], json!(1));
    assert_eq!(
        opening["capabilities"],
        json!(legion_net::stream::STREAM_CAPABILITIES)
    );
    serde_json::from_slice(lines.next().unwrap()).unwrap()
}

fn exit_of(status: std::process::ExitStatus) -> ExitCode {
    ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8)
}

/// A node with a name, in its own temporary directory.
fn node(name: &str) -> Home {
    let home = Home::new();
    home.write_config("node.toml", &format!("name = \"{name}\"\n"));
    home
}

fn legion_home_of(home: &Home) -> PathBuf {
    home.state().parent().unwrap().to_path_buf()
}

fn config_of(home: &Home) -> PathBuf {
    legion_home_of(home).join("config")
}

/// `fleet.toml` on `from`, reaching each of `machines` through the helper in `mode`.
fn fleet(from: &Home, machines: &[(&str, &Home, &str, Vec<String>)]) {
    let mut text = String::new();
    for (name, target, mode, extra) in machines {
        if mode.starts_with(OTHER_BOOT) {
            fs::write(target.home().join("other-boot"), "another boot").unwrap();
        }
        let mut argv = vec![
            std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            HELPER_FLAG.to_owned(),
            (*mode).to_owned(),
            LEGION_BIN.to_owned(),
            legion_home_of(target).to_string_lossy().into_owned(),
            target.home().to_string_lossy().into_owned(),
        ];
        argv.extend(extra.iter().cloned());
        argv.push("rpc".to_owned());
        let quoted: Vec<String> = argv
            .iter()
            .map(|arg| serde_json::to_string(arg).unwrap())
            .collect();
        text.push_str(&format!(
            "[machines.{name}]\ncommand = [{}]\n\n",
            quoted.join(", ")
        ));
    }
    from.write_config("fleet.toml", &text);
}

/// Runs the binary on `home` and gives up, killing it, after `PATIENCE`.
fn run_bounded(home: &Home, args: &[&str]) -> Run {
    let mut child = home
        .command(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("legion {args:?} did not finish within {PATIENCE:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Run {
        code: status.code().unwrap_or(-1),
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

/// `fs.transfer` with these arguments, on `home`.
fn transfer(home: &Home, args: Value, extra: &[&str]) -> Run {
    let text = args.to_string();
    let mut line = vec!["fs.transfer", "--args", text.as_str()];
    line.extend_from_slice(extra);
    run_bounded(home, &line)
}

impl Caller {
    /// `fs.transfer` with these arguments, as the owner.
    fn transfer(&mut self, args: Value) -> Run {
        self.call("fs.transfer", args)
    }

    /// The same, as another principal.
    fn transfer_as(&mut self, principal: &str, args: Value) -> Run {
        self.call_as(principal, "fs.transfer", args)
    }

    /// Waits until a background transfer `principal` may look at has moved its first bytes.
    fn wait_until_moving(&mut self, principal: &str, job: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = ok(&self.call_as(principal, "job.status", json!({"id": job})));
            if status["progress"]["bytes_done"].as_u64().unwrap_or(0) > 0 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the background transfer made no progress: {status}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

/// Waits until `ready` holds, failing the test after [`PATIENCE`].
fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !ready() {
        assert!(Instant::now() < deadline, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn ok(run: &Run) -> Value {
    assert_eq!(
        run.code, 0,
        "stdout: {}\nstderr: {}",
        run.stdout, run.stderr
    );
    run.json()
}

fn refused(run: &Run) -> Value {
    assert_eq!(
        run.code, 1,
        "stdout: {}\nstderr: {}",
        run.stdout, run.stderr
    );
    run.json()
}

/// Bytes that do not repeat in any short pattern, the same every run. Eight at a time, because an
/// unoptimised test makes some tens of megabytes of them.
fn data(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bytes.extend_from_slice(&(mixed ^ (mixed >> 27)).to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

/// Every file under `root`, by its relative path, with its bytes; directories with `None`.
fn tree_of(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Option<Vec<u8>>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                out.push((rel, None));
                walk(root, &path, out);
            } else {
                out.push((rel, Some(fs::read(&path).unwrap())));
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn stream_lines(home: &Home) -> Vec<Value> {
    home.audit()
        .into_iter()
        .filter(|entry| entry["door"] == "stream")
        .collect()
}

fn files_go_every_way_and_land_inside_a_directory() {
    let laptop = node("laptop");
    let pi = node("pi");
    let tower = node("tower");
    // pi's pipe prints a banner first, which the stream reader skips.
    fleet(
        &laptop,
        &[
            ("pi", &pi, "noise", vec![]),
            ("tower", &tower, "node", vec![]),
        ],
    );
    let report = data(300_000, 1);
    fs::write(laptop.home().join("report.bin"), &report).unwrap();

    // local -> remote, into an existing directory under its own name
    let sent = ok(&transfer(
        &laptop,
        json!({"from": "~/report.bin", "to": "pi:~/projects"}),
        &[],
    ));
    assert_eq!(sent["kind"], "file");
    assert_eq!(sent["files_sent"], 1);
    assert_eq!(sent["bytes_sent"], 300_000);
    assert_eq!(sent["to"], "pi:~/projects/report.bin");
    assert!(sent.get("resumed_from").is_none(), "{sent}");
    assert_eq!(
        fs::read(pi.home().join("projects/report.bin")).unwrap(),
        report
    );

    let mut laptop_rpc = laptop.caller();
    // The same again is already there.
    let again = ok(&laptop_rpc.transfer(json!({"from": "~/report.bin", "to": "pi:~/projects"})));
    assert_eq!(again["files_sent"], 0);
    assert_eq!(again["files_unchanged"], 1);

    // remote -> local, naming the destination itself, with parents made on the way
    ok(&laptop_rpc.transfer(json!({"from": "pi:~/projects/report.bin", "to": "~/back/again.bin"})));
    assert_eq!(
        fs::read(laptop.home().join("back/again.bin")).unwrap(),
        report
    );

    // remote -> remote, relayed through this node; a path ending in / is a directory
    let relayed =
        ok(&laptop_rpc
            .transfer(json!({"from": "pi:~/projects/report.bin", "to": "tower:~/inbox/"})));
    assert_eq!(relayed["to"], "tower:~/inbox/report.bin");
    assert_eq!(
        fs::read(tower.home().join("inbox/report.bin")).unwrap(),
        report
    );

    // Each end authorised and recorded its own part.
    let pi_ops: Vec<String> = stream_lines(&pi)
        .iter()
        .map(|e| e["tool"].as_str().unwrap().to_owned())
        .collect();
    for op in ["stream.stat", "stream.put", "stream.get"] {
        assert!(
            pi_ops.iter().any(|tool| tool == op),
            "{op} missing from {pi_ops:?}"
        );
    }
    assert!(
        stream_lines(&tower)
            .iter()
            .any(|e| e["tool"] == "stream.put" && e["principal"] == "owner")
    );
    // The local end is served through the same endpoint and audited the same way.
    let local = stream_lines(&laptop);
    assert!(
        local
            .iter()
            .any(|e| e["tool"] == "stream.get" && e["target"] == "laptop"),
        "{local:?}"
    );
    assert!(
        laptop
            .audit()
            .iter()
            .any(|e| e["tool"] == "fs.transfer" && e["door"] == "cli")
    );

    // legion cp is the same call.
    let cp = run_bounded(
        &laptop,
        &["cp", "~/report.bin", "tower:~/inbox/cp.bin", "--json"],
    );
    assert_eq!(ok(&cp)["files_sent"], 1);
    assert_eq!(fs::read(tower.home().join("inbox/cp.bin")).unwrap(), report);
}

fn a_tree_arrives_whole_and_a_second_run_sends_nothing() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let src = laptop.home().join("projects/app");
    let names = [
        "with space.txt",
        "ünï cödé.txt",
        "-leading-dash",
        "semi;colon & amp",
        "it's.txt",
        "#hash",
        "brackets [1].txt",
        "emoji 🦀.txt",
        "a b/c d/e.txt",
        "deep/er/est/leaf.txt",
    ];
    for (at, name) in names.iter().enumerate() {
        let path = src.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("file {at}")).unwrap();
    }
    fs::create_dir_all(src.join("empty/inner-empty")).unwrap();
    fs::write(src.join("zero.bin"), b"").unwrap();
    let big = data(9 * 1024 * 1024 + 123, 7);
    fs::write(src.join("deep/big.bin"), &big).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("zero.bin", src.join("link")).unwrap();

    let first = ok(&transfer(
        &laptop,
        json!({"from": "~/projects/app", "to": "pi:~/copy"}),
        &[],
    ));
    assert_eq!(first["kind"], "tree");
    assert_eq!(first["files_sent"], names.len() + 2, "{first}");
    assert_eq!(
        first["bytes_sent"],
        big.len()
            + names
                .iter()
                .enumerate()
                .map(|(at, _)| format!("file {at}").len())
                .sum::<usize>()
    );
    assert_eq!(first["skipped"], json!([]), "{first}");
    let dst = pi.home().join("copy");
    assert_eq!(tree_of(&dst), tree_of(&src));
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(dst.join("link")).unwrap(),
        Path::new("zero.bin")
    );

    let second = ok(&transfer(
        &laptop,
        json!({"from": "~/projects/app", "to": "pi:~/copy"}),
        &[],
    ));
    assert_eq!(second["files_sent"], 0, "{second}");
    assert_eq!(second["bytes_sent"], 0);
    assert_eq!(second["files_unchanged"], names.len() + 2);
    // Nothing was packed: only listings happened.
    let packs = stream_lines(&laptop)
        .iter()
        .filter(|e| e["tool"] == "stream.pack")
        .count();
    assert_eq!(packs, 1);

    // Back the other way, into a tree that is already partly there.
    fs::write(dst.join("new on pi.txt"), b"fresh").unwrap();
    let back = ok(&transfer(
        &laptop,
        json!({"from": "pi:~/copy", "to": "~/projects/app"}),
        &[],
    ));
    assert_eq!(back["files_sent"], 1, "{back}");
    assert_eq!(fs::read(src.join("new on pi.txt")).unwrap(), b"fresh");
}

fn delete_checksum_and_exclude_decide_what_changes() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let mut laptop_rpc = laptop.caller();
    let src = laptop.home().join("site");
    fs::create_dir_all(src.join("old/sub")).unwrap();
    fs::create_dir_all(src.join("target/debug")).unwrap();
    fs::write(src.join("index.html"), b"<h1>one</h1>").unwrap();
    fs::write(src.join("old/sub/stale.txt"), b"stale").unwrap();
    fs::write(src.join("build.log"), b"log").unwrap();
    fs::write(src.join("target/debug/app"), b"binary").unwrap();
    let exclude = json!(["*.log", "target/"]);

    let first = ok(&transfer(
        &laptop,
        json!({"from": "~/site", "to": "pi:~/site", "exclude": exclude}),
        &[],
    ));
    assert_eq!(first["files_sent"], 2, "{first}");
    let dst = pi.home().join("site");
    assert!(!dst.join("build.log").exists());
    assert!(!dst.join("target").exists());
    // What the destination has that matches an exclude is its own, and is never deleted.
    fs::write(dst.join("keep.log"), b"theirs").unwrap();

    // Without delete, what the source dropped stays.
    fs::remove_dir_all(src.join("old")).unwrap();
    let kept =
        ok(&laptop_rpc.transfer(json!({"from": "~/site", "to": "pi:~/site", "exclude": exclude})));
    assert_eq!(kept["deleted"], 0);
    assert!(dst.join("old/sub/stale.txt").exists());
    let removed = ok(&laptop_rpc.transfer(
        json!({"from": "~/site", "to": "pi:~/site", "exclude": exclude, "delete": true}),
    ));
    assert_eq!(removed["deleted"], 3, "{removed}");
    assert!(!dst.join("old").exists());
    assert!(dst.join("keep.log").exists());
    assert!(
        stream_lines(&pi)
            .iter()
            .any(|e| e["tool"] == "stream.delete" && e["outcome"] == "ok")
    );

    // Same size and time, different bytes: only checksum notices.
    let index = src.join("index.html");
    let time = fs::metadata(&index).unwrap().modified().unwrap();
    fs::write(&index, b"<h1>two</h1>").unwrap();
    fs::File::options()
        .write(true)
        .open(&index)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let by_time =
        ok(&laptop_rpc.transfer(json!({"from": "~/site", "to": "pi:~/site", "exclude": exclude})));
    assert_eq!(by_time["files_sent"], 0, "{by_time}");
    assert_eq!(fs::read(dst.join("index.html")).unwrap(), b"<h1>one</h1>");
    let by_hash = ok(&laptop_rpc.transfer(
        json!({"from": "~/site", "to": "pi:~/site", "exclude": exclude, "checksum": true}),
    ));
    assert_eq!(by_hash["files_sent"], 1, "{by_hash}");
    assert_eq!(fs::read(dst.join("index.html")).unwrap(), b"<h1>two</h1>");
}

/// Writes each of `files` under `root` with these bytes, and the folders they need.
fn write_all(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// Asserts that this copy is refused, naming `first` as what it would take from the source, that
/// a dry run says exactly the same, and that neither changes anything under `~/p`.
fn assert_source_is_kept(home: &Home, args: &Value, first: &str) {
    let before = tree_of(&home.home().join("p"));
    let mut dry = args.clone();
    dry["dry_run"] = json!(true);
    let planned = refused(&transfer(home, dry, &[]));
    let error = refused(&transfer(home, args.clone(), &[]));
    assert_eq!(tree_of(&home.home().join("p")), before, "{args}");
    assert_eq!(planned, error, "{args}");
    assert_eq!(error["code"], "invalid_args", "{args}: {error}");
    assert_eq!(
        error["details"]["source_entries"][0], first,
        "{args}: {error}"
    );
    let message = error["message"].as_str().unwrap();
    for end in ["from", "to"] {
        assert!(message.contains(args[end].as_str().unwrap()), "{error}");
    }
    // Each way out is offered only where it is one.
    let hint = error["hint"].as_str().unwrap();
    assert!(hint.contains("Nothing was changed"), "{error}");
    for (words, change) in [
        ("leave out delete", ("delete", json!(false))),
        ("if_exists", ("if_exists", json!("skip"))),
    ] {
        let mut instead = args.clone();
        instead[change.0] = change.1;
        instead["dry_run"] = json!(true);
        let works = transfer(home, instead, &[]).code == 0;
        assert!(works || !hint.contains(words), "{args}: {error}");
    }
}

fn a_copy_never_removes_or_replaces_a_part_of_its_own_source() {
    let plain: &[(&str, &str)] = &[("src/a", "one"), ("src/b", "two")];
    // What is there, the two ends, whether with delete, and the first entry that would be lost.
    type Case<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str, bool, &'a str);
    let cases: &[Case] = &[
        // The folder would make room for the file of its name, and then be gone when it is packed.
        (
            &[("src/precious", "one"), ("src/src", "two")],
            "~/p/src",
            "~/p",
            true,
            "src",
        ),
        (plain, "~/p/src", "~/p", true, "src"),
        (plain, "~/p/src", "{home}/p", true, "src"),
        (plain, "{home}/p/src", "~/p/", true, "src"),
        (
            &[("a/src/f", "one"), ("a/other", "two")],
            "~/p/a/src",
            "~/p",
            true,
            "a/src",
        ),
        // Without delete, a folder still makes room where a file is, and a file replaces a file.
        (
            &[("src/a", "one"), ("src/src/a/x", "in")],
            "~/p/src",
            "~/p",
            false,
            "src/a",
        ),
        (
            &[("src/a", "one"), ("src/src/a", "another")],
            "~/p/src",
            "~/p",
            false,
            "src/a",
        ),
        // Leaving out delete would not keep that one.
        (
            &[("src/a", "one"), ("src/src/a", "another")],
            "~/p/src",
            "~/p",
            true,
            "src/a",
        ),
        // The destination lies inside the source.
        (
            &[("src/a", "one"), ("src/back/old", "old")],
            "~/p/src",
            "~/p/src/back",
            true,
            "old",
        ),
        (
            &[("src/a", "one"), ("src/back/a", "older")],
            "~/p/src",
            "~/p/src/back",
            false,
            "a",
        ),
    ];
    std::thread::scope(|scope| {
        for (files, from, to, delete, first) in cases {
            scope.spawn(move || {
                let tower = node("tower");
                write_all(&tower.home().join("p"), files);
                let home = tower.home().to_string_lossy().into_owned();
                let args = json!({
                    "from": from.replace("{home}", &home),
                    "to": to.replace("{home}", &home),
                    "delete": delete,
                });
                assert_source_is_kept(&tower, &args, first);
            });
        }
    });

    let tower = node("tower");
    let p = tower.home().join("p");
    write_all(&p, &[("src/a", "one"), ("src/deep/keep", "two")]);
    // What is left out of the copy is a part of the folder all the same.
    let args =
        json!({"from": "~/p/src", "to": "~/p", "delete": true, "exclude": ["a", "deep/keep"]});
    assert_source_is_kept(&tower, &args, "src");
    // So is what is left out of a destination inside the source, if not all of it is.
    write_all(
        &p,
        &[
            ("src/back/keep.db", "three"),
            ("src/back/a", "older"),
            ("src/back/in/x", "four"),
        ],
    );
    for (exclude, delete, first) in [
        ("back/*.db", true, "in"),
        ("back/a", false, "a"),
        ("back/in/", true, "in"),
        ("back/in/x", true, "in"),
    ] {
        let args = json!({
            "from": "~/p/src", "to": "~/p/src/back", "delete": delete, "exclude": [exclude]
        });
        let error = refused(&transfer(&tower, args.clone(), &[]));
        let lost = error["details"]["source_entries"].as_array().unwrap();
        assert!(lost.contains(&json!(first)), "{args}: {error}");
        assert_source_is_kept(&tower, &args, lost[0].as_str().unwrap());
    }
    // Written in other letters, where that is the same folder.
    if tower.home().join("P").exists() {
        for (from, to) in [("~/P/SRC", "~/p"), ("~/p/src", "~/P")] {
            let args = json!({"from": from, "to": to, "delete": true});
            assert_source_is_kept(&tower, &args, "src");
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("p/src", tower.home().join("to-src")).unwrap();
        std::os::unix::fs::symlink("p", tower.home().join("to-p")).unwrap();
        for (from, to) in [
            ("~/to-src", "~/p"),
            ("~/p/src", "~/to-p"),
            ("~/to-src", "~/to-p"),
        ] {
            let args = json!({"from": from, "to": to, "delete": true});
            assert_source_is_kept(&tower, &args, "src");
        }
        // A pipe is not copied, but a file sent to its place would replace it.
        write_all(&p, &[("src/src/pipe", "a file")]);
        let pipe = p.join("src/pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        let args = json!({"from": "~/p/src", "to": "~/p"});
        let error = refused(&transfer(&tower, args, &[]));
        assert_eq!(
            error["details"]["source_entries"],
            json!(["src/pipe"]),
            "{error}"
        );
        assert!(!fs::symlink_metadata(&pipe).unwrap().is_file());
    }
}

fn a_copy_beside_or_inside_its_source_goes_on_where_nothing_of_it_is_lost() {
    let tower = node("tower");
    let mut rpc = tower.caller();
    let p = tower.home().join("p");
    let src = p.join("src");
    // `src/src` is a file where the destination has the source: it is held back as before.
    write_all(
        &p,
        &[("src/a", "one"), ("src/b/c", "two"), ("src/src", "three")],
    );
    let before = tree_of(&src);
    let up = json!({"from": "~/p/src", "to": "~/p"});
    let first = ok(&rpc.transfer(up.clone()));
    assert_eq!(first["files_sent"], 2, "{first}");
    assert_eq!(first["conflicts"][0]["path"], "src", "{first}");
    assert_eq!(fs::read(p.join("b/c")).unwrap(), b"two");
    assert_eq!(tree_of(&src), before);
    let second = ok(&rpc.transfer(up));
    assert_eq!(second["files_sent"], 0, "{second}");

    // With the source excluded, the rest of its parent is made the same as it.
    fs::write(p.join("extra"), b"x").unwrap();
    let mirrored =
        ok(&rpc
            .transfer(json!({"from": "~/p/src", "to": "~/p", "delete": true, "exclude": ["src"]})));
    assert_eq!(mirrored["deleted"], 1, "{mirrored}");
    assert!(!p.join("extra").exists());
    assert_eq!(tree_of(&src), before);

    // Onto itself there is nothing to do.
    let same = ok(&rpc.transfer(json!({"from": "~/p/src", "to": "~/p/src", "delete": true})));
    assert_eq!(
        (&same["files_sent"], &same["deleted"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(tree_of(&src), before);

    #[cfg(unix)]
    {
        // A backslash in a name does not make one folder lie in another.
        write_all(
            &tower.home(),
            &[(r"s\t/src/a", "one"), ("s/t/src/b", "two")],
        );
        let apart = json!({"from": r"~/s\t/src", "to": "~/s/t", "delete": true});
        assert_eq!(ok(&rpc.transfer(apart))["deleted"], 2);

        // A link on the way to the source makes room, and the source still arrives.
        let links = tower.home().join("links");
        write_all(
            &tower.home(),
            &[
                ("data/link", "file"),
                ("data/b", "b"),
                ("deep/src/d/x", "x"),
            ],
        );
        for (link, target, from, arrived) in [
            ("link", "../data", "~/links/link", "link"),
            ("d", "../deep", "~/links/d/src", "d/x"),
        ] {
            fs::create_dir_all(&links).unwrap();
            std::os::unix::fs::symlink(target, links.join(link)).unwrap();
            let before = (
                tree_of(&tower.home().join("data")),
                tree_of(&tower.home().join("deep")),
            );
            let done = ok(&rpc.transfer(json!({"from": from, "to": "~/links", "delete": true})));
            assert_eq!(done["skipped"], json!([]), "{done}");
            assert!(links.join(arrived).is_file(), "{done}");
            let after = (
                tree_of(&tower.home().join("data")),
                tree_of(&tower.home().join("deep")),
            );
            assert_eq!(after, before);
            fs::remove_dir_all(&links).unwrap();
        }
    }

    #[cfg(unix)]
    {
        // The destination is named by a link that gives way to one that leads to another folder.
        write_all(
            &tower.home(),
            &[
                ("self/other/extra", "only here"),
                ("self/p/extra", "extra"),
                ("self/s/new", "new"),
            ],
        );
        let root = tower.home().join("self");
        std::os::unix::fs::symlink(".", root.join("p/self")).unwrap();
        std::os::unix::fs::symlink("../other", root.join("s/self")).unwrap();
        let args = json!({"from": "~/self/s", "to": "~/self/p/self", "delete": true});
        let done = ok(&rpc.transfer(args));
        assert!(root.join("other/extra").exists(), "{done}");
        assert_eq!(names_in(&root.join("p")), ["new", "self"], "{done}");

        // Where a folder with such a name really is cannot be said, be it the destination or the
        // source.
        fs::remove_dir_all(&root).unwrap();
        write_all(
            &root,
            &[
                ("d/old", "old"),
                ("other/extra", "only here"),
                ("p\u{fffd}/extra", "extra"),
                ("s/new", "new"),
            ],
        );
        for (target, link) in [
            ("p\u{fffd}", "alias"),
            ("../p\u{fffd}", "d/self"),
            (".", "p\u{fffd}/self"),
            ("../other", "s/self"),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
        }
        let names = || ["d", "other", "p\u{fffd}"].map(|dir| names_in(&root.join(dir)));
        let before = names();
        for (from, to) in [("s", "alias/self"), ("d/self", "d")] {
            for (delete, dry_run) in [(true, true), (true, false), (false, true), (false, false)] {
                let args = json!({
                    "from": format!("~/self/{from}"), "to": format!("~/self/{to}"),
                    "delete": delete, "dry_run": dry_run,
                });
                let error = refused(&rpc.transfer(args));
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("cannot be written as text"), "{error}");
                assert_eq!(names(), before, "{error}");
            }
        }
        // What deletes nothing there and replaces no link changes no way.
        for more in [
            json!({"if_exists": "skip"}),
            json!({"if_exists": "rename"}),
            json!({"if_exists": "replace", "exclude": ["self"]}),
        ] {
            fs::write(root.join("s/new"), more.to_string()).unwrap();
            let mut args = json!({"from": "~/self/s", "to": "~/self/alias/self"});
            let all = args.as_object_mut().unwrap();
            all.extend(more.as_object().unwrap().clone());
            let done = ok(&rpc.transfer(args));
            assert_eq!(names()[1], before[1], "{done}");
        }
        let arrived = fs::read_to_string(root.join("p\u{fffd}/new")).unwrap();
        assert!(arrived.contains("exclude"), "{arrived}");
        // A link that cannot be listed gives way like any other.
        use std::os::unix::ffi::OsStrExt;
        fs::remove_file(root.join("p\u{fffd}/self")).unwrap();
        let itself = std::ffi::OsStr::from_bytes(b"odd\xff/..");
        std::os::unix::fs::symlink(itself, root.join("p\u{fffd}/self")).unwrap();
        // Also when so many cannot be that the listing does not name it.
        for others in [0, 2000] {
            for n in 0..others {
                let name = format!("p\u{fffd}/a{n:0200}");
                std::os::unix::fs::symlink(itself, root.join(name)).unwrap();
            }
            let args = json!({"from": "~/self/s", "to": "~/self/alias"});
            let error = refused(&rpc.transfer(args));
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("cannot be written as text"), "{error}");
        }
    }

    // Into a new folder inside itself, where nothing is that a pattern in other letters could hide,
    // and into one that is excluded from the source.
    ok(&rpc.transfer(
        json!({"from": "~/p/src", "to": "~/p/src/back", "delete": true, "exclude": ["A"]}),
    ));
    assert_eq!(tree_of(&src.join("back")), before);
    write_all(&src, &[("a", "newer"), ("back/old", "old")]);
    let kept = ok(&rpc.transfer(
        json!({"from": "~/p/src", "to": "~/p/src/back", "delete": true, "exclude": ["back/"]}),
    ));
    assert_eq!(kept["deleted"], 1, "{kept}");
    assert_eq!(fs::read(src.join("back/a")).unwrap(), b"newer");

    // A folder without letters in it does not tell whether case counts. The one above it does.
    write_all(&tower.home(), &[("1/Build/3", "three")]);
    if !tower.home().join("P").exists() {
        fs::create_dir(tower.home().join("1/9")).unwrap();
        ok(&rpc.transfer(json!({"from": "~/1", "to": "~/1/9", "exclude": ["build/"]})));
        assert!(tower.home().join("1/9/Build/3").exists());
    }

    // What is there is left alone by skip and rename, and new files only add to the source.
    write_all(
        &tower.home().join("q"),
        &[
            ("src/a", "one"),
            ("src/src/a", "another"),
            ("src/src/new", "n"),
        ],
    );
    for mode in ["skip", "rename"] {
        ok(&rpc.transfer(json!({"from": "~/q/src", "to": "~/q", "if_exists": mode})));
        let q = tower.home().join("q/src");
        assert_eq!(fs::read(q.join("a")).unwrap(), b"one", "{mode}");
        assert_eq!(fs::read(q.join("new")).unwrap(), b"n", "{mode}");
    }
}

fn a_second_name_of_the_machine_does_not_hide_that_a_copy_hits_its_source() {
    let tower = node("tower");
    let pi = node("pi");
    let boot = tower.home().join("boot");
    fs::write(&boot, "another boot").unwrap();
    let file = |path: &Path| vec![path.to_string_lossy().into_owned()];
    fleet(
        &tower,
        &[
            ("twin", &tower, "node", vec![]),
            ("other", &tower, "boot", file(&boot)),
            ("unsure", &tower, "boot", file(&tower.home().join("none"))),
            ("pi", &pi, "node", vec![]),
        ],
    );
    let files = [("src/precious", "one"), ("src/src", "two")];
    write_all(&tower.home().join("p"), &files);
    for (from, to) in [
        ("~/p/src", "twin:~/p"),
        ("twin:~/p/src", "~/p"),
        ("twin:~/p/src", "twin:~/p"),
        ("~/p/src", "unsure:~/p"),
    ] {
        let args = json!({"from": from, "to": to, "delete": true});
        assert_source_is_kept(&tower, &args, "src");
    }
    // Folders of two machines can have the same identities by chance. Another boot tells.
    let apart = ok(&transfer(
        &tower,
        json!({"from": "~/p/src", "to": "other:~/p", "delete": true, "dry_run": true}),
        &[],
    ));
    assert_eq!(apart["deleted"], 3, "{apart}");

    // The same paths on another machine have nothing to do with the source.
    write_all(&pi.home().join("p"), &files);
    let done = ok(&transfer(
        &tower,
        json!({"from": "~/p/src", "to": "pi:~/p", "delete": true}),
        &[],
    ));
    assert_eq!(done["files_sent"], 2, "{done}");
    assert_eq!(fs::read(pi.home().join("p/src")).unwrap(), b"two");
}

/// The folders with these modes can be entered and not listed, unless the test runs as root. What
/// is refused then is refused here too, as the same files are in the listing.
#[cfg(unix)]
fn what_a_listing_does_not_name_is_not_taken_for_absent() {
    use std::os::unix::fs::PermissionsExt;
    let tower = node("tower");
    fleet(&tower, &[("twin", &tower, "node", vec![])]);
    let p = tower.home().join("p");
    // What is there, a folder and its mode, the two ends below `~/p`, and what would be lost.
    type Case<'a> = (
        &'a [(&'a str, &'a str)],
        Option<(&'a str, u32)>,
        &'a str,
        &'a str,
        &'a str,
    );
    let cases: &[Case] = &[
        (
            &[
                ("src/a", "one"),
                ("src/stuff.legion-part/a", "older"),
                ("src/stuff.legion-part/only", "copy"),
            ],
            None,
            "/src",
            "/src/stuff.legion-part",
            "a",
        ),
        (
            &[
                ("src/a", "one"),
                ("src/locked/back/a", "older"),
                ("src/locked/back/only", "copy"),
            ],
            Some(("src/locked", 0o111)),
            "/src",
            "/src/locked/back",
            "a",
        ),
        (
            &[("src/a", "one"), ("src/hidden/sub/a", "older")],
            Some(("src/hidden", 0o311)),
            "/src",
            "/src/hidden/sub",
            "a",
        ),
        // The other way round, with the closed folder above the source and in it.
        (
            &[("locked/src/a", "one"), ("locked/src/locked/src/a", "in")],
            Some(("locked", 0o111)),
            "/locked/src",
            "",
            "locked/src/a",
        ),
        (
            &[("src/locked/a", "one"), ("src/src/locked/a", "in")],
            Some(("src/locked", 0o111)),
            "/src",
            "",
            "src/locked/a",
        ),
    ];
    for (files, closed, from, to, lost) in cases {
        let _ = fs::remove_dir_all(&p);
        write_all(&p, files);
        let set = |mode: u32| {
            if let Some((dir, _)) = closed {
                fs::set_permissions(p.join(dir), fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        let close = || set(closed.map_or(0, |(_, mode)| mode));
        let before = tree_of(&p);
        for (one, other) in [("", ""), ("twin:", ""), ("", "twin:")] {
            for (delete, dry_run) in [(false, true), (false, false), (true, true), (true, false)] {
                let args = json!({
                    "from": format!("{one}~/p{from}"), "to": format!("{other}~/p{to}"),
                    "delete": delete, "dry_run": dry_run,
                });
                close();
                let error = refused(&transfer(&tower, args.clone(), &[]));
                set(0o755);
                assert_eq!(tree_of(&p), before, "{args}: {error}");
                assert_eq!(error["code"], "invalid_args", "{args}: {error}");
                let entries = error["details"]["source_entries"].as_array().unwrap();
                assert!(entries.contains(&json!(lost)), "{args}: {error}");
            }
        }
        // Excluded as a whole it is free, as the hint says, listed or not.
        let inner = if from.len() > to.len() { from } else { to };
        let inner = inner.trim_start_matches("/src/").trim_start_matches('/');
        close();
        let done = ok(&transfer(
            &tower,
            json!({
                "from": format!("~/p{from}"), "to": format!("~/p{to}"),
                "delete": true, "exclude": [format!("{inner}/")],
            }),
            &[],
        ));
        set(0o755);
        for (path, text) in *files {
            if p.join(path).starts_with(p.join(&from[1..])) && !path.contains(inner) {
                assert_eq!(fs::read(p.join(path)).unwrap(), text.as_bytes(), "{done}");
            }
        }
    }

    // A closed folder beside the source has none of it, so the rest is copied.
    let _ = fs::remove_dir_all(&p);
    write_all(
        &p,
        &[("src/a", "one"), ("src/b/c", "two"), ("closed/x", "x")],
    );
    fs::set_permissions(p.join("closed"), fs::Permissions::from_mode(0o111)).unwrap();
    let done = ok(&transfer(
        &tower,
        json!({"from": "~/p/src", "to": "~/p"}),
        &[],
    ));
    fs::set_permissions(p.join("closed"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(done["files_sent"], 2, "{done}");

    // A name that is not UTF-8, which only Linux takes, is skipped with all that is in it.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let odd = p
            .join("src")
            .join(std::ffi::OsStr::from_bytes(b"b\xff/back"));
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join("a"), "older").unwrap();
        std::os::unix::fs::symlink(&odd, tower.home().join("odd")).unwrap();
        for dry_run in [true, false] {
            let args = json!({"from": "~/p/src", "to": "~/odd", "dry_run": dry_run});
            let error = refused(&transfer(&tower, args, &[]));
            assert_eq!(error["details"]["source_entries"], json!(["a"]), "{error}");
            assert_eq!(fs::read(odd.join("a")).unwrap(), b"older");
        }
    }

    // A pattern in other letters hides a folder that a file is sent to where case is ignored.
    let _ = fs::remove_dir_all(&p);
    write_all(&p, &[("src/Deep/a", "one"), ("src/src/deep/a", "in")]);
    if p.join("SRC").exists() {
        let args = json!({"from": "~/p/src", "to": "~/p", "exclude": ["Deep"]});
        let error = refused(&transfer(&tower, args, &[]));
        let lost = &error["details"]["source_entries"];
        assert_eq!(lost, &json!(["src/deep/a"]), "{error}");
        assert_eq!(fs::read(p.join("src/Deep/a")).unwrap(), b"one");
    }

    // The source holds a folder of its own name, written in the other form of the same letter.
    let (own, inner) = ("caf\u{e9}", "cafe\u{301}/a");
    write_all(
        &p,
        &[("caf\u{e9}/a", "one"), ("caf\u{e9}/cafe\u{301}/a", "in")],
    );
    if p.join(inner).exists() {
        let args = json!({"from": format!("~/p/{own}"), "to": "~/p"});
        let error = refused(&transfer(&tower, args, &[]));
        let lost = &error["details"]["source_entries"];
        assert_eq!(lost, &json!([inner]), "{error}");
        assert_eq!(fs::read(p.join("caf\u{e9}/a")).unwrap(), b"one");
    }
}

/// Each place is a path in `~/t` with what is there: the text of a file, or `-> ` and where a link
/// leads. A folder ends in `/`, and only an empty one is named.
#[cfg(all(unix, feature = "move-between-places"))]
fn a_move_by_a_link_that_gives_way_takes_only_its_source() {
    fn places(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in &entries {
            let (path, kind) = (entry.path(), entry.file_type().unwrap());
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.push((rel, format!("-> {}", target.display())));
            } else if !kind.is_dir() {
                out.push((rel, fs::read_to_string(&path).unwrap()));
            } else if fs::read_dir(&path).unwrap().next().is_none() {
                out.push((format!("{rel}/"), String::new()));
            } else {
                places(root, &path, out);
            }
        }
    }
    type Places<'a> = &'a [(&'a str, &'a str)];
    let cases: &[(Places, &str, &str, bool, Places)] = &[
        // Nothing is in the way: the link goes, and the folder it led to is left empty.
        (
            &[("data/b", "b"), ("p/link", "-> ../data")],
            "p/link",
            "p",
            false,
            &[("data/", ""), ("p/b", "b")],
        ),
        (
            &[("data/b", "b"), ("p/link", "-> ../data"), ("p/x", "-> b")],
            "p/link",
            "p",
            false,
            &[("data/", ""), ("p/b", "b"), ("p/x", "-> b")],
        ),
        // A file takes the place of the link.
        (
            &[
                ("data/b", "b"),
                ("data/link", "file"),
                ("p/link", "-> ../data"),
            ],
            "p/link",
            "p",
            false,
            &[("data/", ""), ("p/b", "b"), ("p/link", "file")],
        ),
        // The source holds the very same link, so the one at the destination has arrived.
        (
            &[
                ("data/b", "b"),
                ("data/link", "-> ../data"),
                ("p/link", "-> ../data"),
            ],
            "p/link",
            "p",
            false,
            &[("data/", ""), ("p/b", "b"), ("p/link", "-> ../data")],
        ),
        // The link is further up, or is deleted as what the source does not have.
        (
            &[("deep/src/d/x", "x"), ("p/d", "-> ../deep")],
            "p/d/src",
            "p",
            false,
            &[("deep/", ""), ("p/d/x", "x")],
        ),
        (
            &[("data/b", "b"), ("p/link", "-> ../data")],
            "p/link",
            "p",
            true,
            &[("data/", ""), ("p/b", "b")],
        ),
        // What takes the place leads to a folder that holds the same file.
        (
            &[
                ("L", "-> p/link"),
                ("data/a", "same"),
                ("data/link", "-> ../other"),
                ("other/a", "same"),
                ("p/link", "-> ../data"),
            ],
            "L",
            "p",
            false,
            &[
                ("L", "-> p/link"),
                ("data/", ""),
                ("other/a", "same"),
                ("p/a", "same"),
                ("p/link", "-> ../other"),
            ],
        ),
        // The way to the link leads to another folder by then, which has one of its name.
        (
            &[
                ("data/a", "a"),
                ("data/d", "-> ../other"),
                ("deep/link", "-> ../data"),
                ("other/link", "only here"),
                ("p/d", "-> ../deep"),
            ],
            "p/d/link",
            "p",
            false,
            &[
                ("data/", ""),
                ("deep/", ""),
                ("other/link", "only here"),
                ("p/a", "a"),
                ("p/d", "-> ../other"),
            ],
        ),
        (
            &[
                ("data/a", "a"),
                ("data/d", "-> ../other"),
                ("deep/link", "-> ../data"),
                ("other/link", "-> ../elsewhere"),
                ("p/d", "-> ../deep"),
                ("p/extra", "extra"),
            ],
            "p/d/link",
            "p",
            true,
            &[
                ("data/", ""),
                ("deep/", ""),
                ("other/link", "-> ../elsewhere"),
                ("p/a", "a"),
                ("p/d", "-> ../other"),
            ],
        ),
        // Or to none, as a file is in the way.
        (
            &[
                ("data/a", "a"),
                ("data/d", "file"),
                ("deep/link", "-> ../data"),
                ("p/d", "-> ../deep"),
            ],
            "p/d/link",
            "p",
            false,
            &[("data/", ""), ("deep/", ""), ("p/a", "a"), ("p/d", "file")],
        ),
        // To another link to the same folder.
        (
            &[
                ("data/a", "a"),
                ("data/x", "-> ../other"),
                ("other/link", "-> ../data"),
                ("p/x/link", "-> ../../data"),
            ],
            "p/x/link",
            "p",
            true,
            &[
                ("data/", ""),
                ("other/link", "-> ../data"),
                ("p/a", "a"),
                ("p/x", "-> ../other"),
            ],
        ),
        // A backslash may be a letter of the name, and then `L` is another link.
        (
            &[
                ("L", "-> data"),
                ("L\\", "-> data"),
                ("data/a", "a"),
                ("data/in/b", "b"),
                ("p/x", "-> a"),
            ],
            "L\\",
            "p",
            false,
            &[
                ("L", "-> data"),
                ("L\\", "-> data"),
                ("data/", ""),
                ("p/a", "a"),
                ("p/in/b", "b"),
                ("p/x", "-> a"),
            ],
        ),
        // The destination is named by a link that is replaced there, or moved with the source.
        (
            &[
                ("other/extra", "only here"),
                ("p/extra", "extra"),
                ("p/self", "-> ."),
                ("s/a", "a"),
                ("s/self", "-> ../other"),
            ],
            "s",
            "p/self",
            true,
            &[
                ("other/extra", "only here"),
                ("p/a", "a"),
                ("p/self", "-> ../other"),
            ],
        ),
        (
            &[("out/b", "b"), ("s/a", "a"), ("s/out", "-> ../out")],
            "s",
            "s/out",
            true,
            &[("out/a", "a"), ("out/out", "-> ../out")],
        ),
    ];
    let tower = node("tower");
    fleet(&tower, &[("twin", &tower, "node", vec![])]);
    let t = tower.home().join("t");
    let owned = |places: Places| -> Vec<(String, String)> {
        let places = places.iter();
        places
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    };
    let there = || {
        let mut out = Vec::new();
        places(&t, &t, &mut out);
        out
    };
    let put = |places: Places| {
        let _ = fs::remove_dir_all(&t);
        for (path, what) in places {
            let path = t.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            match what.strip_prefix("-> ") {
                Some(target) => std::os::unix::fs::symlink(target, path).unwrap(),
                None => fs::write(path, what).unwrap(),
            }
        }
    };
    for (before, from_name, to, delete, after) in cases {
        for from in [
            format!("~/t/{from_name}"),
            format!("twin:{}/{from_name}", t.display()),
        ] {
            put(before);
            for dry_run in [true, false] {
                let args = json!({
                    "from": from, "to": format!("~/t/{to}"), "move": true, "delete": delete,
                    "dry_run": dry_run,
                });
                let moved = ok(&transfer(&tower, args, &[]));
                let want = owned(if dry_run { before } else { after });
                assert_eq!(there(), want, "{from}: {moved}");
                // A link that is kept since it may be another one now is named.
                let kept = !dry_run
                    && (["L\\", "p/x/link"].contains(from_name)
                        || (*from_name == "L" && after.iter().any(|(path, _)| *path == "L")));
                let said = moved["skipped"].to_string().contains("not removed: ");
                assert_eq!(said, kept, "{from}: {moved}");
            }
        }
    }

    // What arrives beside the link under another name does not take its place.
    put(&[
        ("data/b", "b"),
        ("data/link", "file"),
        ("p/link", "-> ../data"),
    ]);
    let args = json!({"from": "~/t/p/link", "to": "~/t/p", "move": true, "if_exists": "rename"});
    let moved = ok(&transfer(&tower, args, &[]));
    let want = owned(&[("data/", ""), ("p/b", "b"), ("p/link (2)", "file")]);
    assert_eq!(there(), want, "{moved}");

    // A link that a pattern in other letters hides from the listing, where case is ignored.
    let _ = fs::remove_dir_all(&t);
    write_all(&t, &[("data/a", "same"), ("other/a", "same"), ("p/b", "b")]);
    if t.join("DATA").exists() {
        for (target, link) in [
            ("../data", "p/Link"),
            ("p/Link", "L"),
            ("../other", "data/link"),
        ] {
            std::os::unix::fs::symlink(target, t.join(link)).unwrap();
        }
        let args = json!({"from": "~/t/L", "to": "~/t/p", "move": true, "exclude": ["Link"]});
        let moved = ok(&transfer(&tower, args, &[]));
        let left = ["p/a", "other/a", "data/a"].map(|path| t.join(path).is_file());
        assert_eq!(left, [true, true, false], "{moved}");
    }

    // A link that the listing only skips, as its target is not UTF-8, which only Linux takes.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let _ = fs::remove_dir_all(&t);
        write_all(&t, &[("data/a", "same"), ("other/a", "same"), ("p/b", "b")]);
        fs::create_dir(t.join(std::ffi::OsStr::from_bytes(b"odd\xff"))).unwrap();
        let target = std::ffi::OsStr::from_bytes(b"../odd\xff/../data");
        for (target, link) in [
            (target, "p/link"),
            ("p/link".as_ref(), "L"),
            ("../other".as_ref(), "data/link"),
        ] {
            std::os::unix::fs::symlink(target, t.join(link)).unwrap();
        }
        let args = json!({"from": "~/t/L", "to": "~/t/p", "move": true});
        let moved = ok(&transfer(&tower, args, &[]));
        let left = ["p/a", "other/a", "data/a"].map(|path| t.join(path).is_file());
        assert_eq!(left, [true, true, false], "{moved}");

        // Of a source whose real path is no text, that cannot be made sure, so nothing is done.
        let real = t.join(std::ffi::OsStr::from_bytes(b"odd\xff"));
        fs::write(real.join("a"), "same").unwrap();
        std::os::unix::fs::symlink(&real, t.join("p/odd")).unwrap();
        for dry_run in [true, false] {
            let args =
                json!({"from": "~/t/p/odd", "to": "~/t/p", "move": true, "dry_run": dry_run});
            let error = refused(&transfer(&tower, args, &[]));
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("cannot be written as text"), "{error}");
            assert_eq!(fs::read(real.join("a")).unwrap(), b"same", "{error}");
        }
    }
}

#[cfg(feature = "move-between-places")]
fn a_move_into_its_source_under_a_second_name_is_refused_whatever_is_excluded() {
    let tower = node("tower");
    let none = tower.home().join("none").to_string_lossy().into_owned();
    fleet(
        &tower,
        &[
            ("twin", &tower, "node", vec![]),
            ("unsure", &tower, "boot", vec![none]),
        ],
    );
    let src = tower.home().join("src");
    // Names the listing leaves out, or that cannot be asked about.
    let mut dirs = vec!["sub", "stuff.legion-part"];
    if cfg!(unix) {
        dirs.push("local:sub");
    }
    for dir in dirs {
        write_all(&src, &[("a/file", "one"), (&format!("{dir}/a"), "two")]);
        let before = tree_of(&src);
        for (from, to) in [
            ("twin:~/src", format!("~/src/{dir}")),
            ("~/src", format!("twin:~/src/{dir}")),
            ("twin:~/src", format!("~/src/{dir}/new/one")),
            ("unsure:~/src", format!("~/src/{dir}")),
            ("twin:~/src", "~/src".to_owned()),
        ] {
            for dry_run in [true, false] {
                let error = refused(&transfer(
                    &tower,
                    json!({
                        "from": from, "to": to, "move": true, "dry_run": dry_run,
                        "exclude": [format!("{dir}/")],
                    }),
                    &[],
                ));
                assert_eq!(error["code"], "invalid_args", "{error}");
                assert!(
                    error["message"].as_str().unwrap().contains("one machine"),
                    "{error}"
                );
                assert_eq!(tree_of(&src), before, "{from} to {to}");
            }
        }
        fs::remove_dir_all(&src).unwrap();
    }
}

fn a_dry_run_changes_nothing() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let src = laptop.home().join("docs");
    fs::create_dir_all(src.join("a")).unwrap();
    fs::write(src.join("a/one.txt"), b"1").unwrap();
    fs::write(src.join("two.txt"), b"22").unwrap();
    fs::create_dir_all(pi.home().join("docs")).unwrap();
    fs::write(pi.home().join("docs/extra.txt"), b"x").unwrap();
    let before = tree_of(&pi.home());

    let plan = ok(&transfer(
        &laptop,
        json!({"from": "~/docs", "to": "pi:~/docs", "delete": true, "dry_run": true}),
        &[],
    ));
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["files_sent"], 2);
    assert_eq!(plan["bytes_sent"], 3);
    assert_eq!(plan["deleted"], 1);
    assert_eq!(plan["would_send"], json!(["a", "a/one.txt", "two.txt"]));
    assert_eq!(plan["would_delete"], json!(["extra.txt"]));
    assert_eq!(tree_of(&pi.home()), before);
    let file = ok(&transfer(
        &laptop,
        json!({"from": "~/docs/two.txt", "to": "pi:~/new/two.txt", "dry_run": true}),
        &[],
    ));
    assert_eq!(file["files_sent"], 1);
    assert!(!pi.home().join("new").exists());
    let changing = ["stream.put", "stream.unpack", "stream.delete"];
    assert!(
        stream_lines(&pi)
            .iter()
            .all(|e| !changing.contains(&e["tool"].as_str().unwrap()))
    );

    let cp = run_bounded(
        &laptop,
        &[
            "cp",
            "--dry-run",
            "~/docs",
            "pi:~/docs",
            "--delete",
            "--json",
        ],
    );
    assert_eq!(ok(&cp)["would_delete"], json!(["extra.txt"]));
    assert_eq!(tree_of(&pi.home()), before);
}

fn an_interrupted_file_resumes_where_it_stopped() {
    let laptop = node("laptop");
    let pi = node("pi");
    let marker = laptop.home().join("cut-marker");
    let limit = 1_000_000u64;
    fleet(
        &laptop,
        &[(
            "pi",
            &pi,
            "cut",
            vec![marker.to_string_lossy().into_owned(), limit.to_string()],
        )],
    );
    let big = data(3 * 1024 * 1024, 3);
    fs::write(laptop.home().join("big.bin"), &big).unwrap();

    let cut = refused(&transfer(
        &laptop,
        json!({"from": "~/big.bin", "to": "pi:~/big.bin"}),
        &[],
    ));
    assert_eq!(cut["machine"], "pi", "{cut}");
    assert!(marker.exists());
    assert!(!pi.home().join("big.bin").exists());
    let partial = pi.home().join("big.bin.legion-part");
    assert_eq!(fs::metadata(&partial).unwrap().len(), limit);

    let dry = ok(&transfer(
        &laptop,
        json!({"from": "~/big.bin", "to": "pi:~/big.bin", "dry_run": true}),
        &[],
    ));
    assert_eq!(dry["resumed_from"], limit);
    let resumed = ok(&transfer(
        &laptop,
        json!({"from": "~/big.bin", "to": "pi:~/big.bin"}),
        &[],
    ));
    assert_eq!(resumed["resumed_from"], limit, "{resumed}");
    assert_eq!(resumed["bytes_sent"], big.len() as u64 - limit);
    assert_eq!(fs::read(pi.home().join("big.bin")).unwrap(), big);
    assert!(!partial.exists());

    // A partial file that is not a prefix of the source (it changed since) is dropped once its
    // hash fails, and the file is sent whole.
    fs::write(pi.home().join("other.bin.legion-part"), data(1000, 99)).unwrap();
    fs::write(laptop.home().join("other.bin"), data(5000, 4)).unwrap();
    let restarted = ok(&transfer(
        &laptop,
        json!({"from": "~/other.bin", "to": "pi:~/other.bin"}),
        &[],
    ));
    assert!(restarted.get("resumed_from").is_none(), "{restarted}");
    assert_eq!(
        fs::read(pi.home().join("other.bin")).unwrap(),
        data(5000, 4)
    );
}

const BLOCK: usize = 64 * 1024;
/// Big enough for its blocks to be compared in a tree too, and not a whole number of them.
const BIG: usize = 40 * 1024 * 1024 + 1000;

/// What a directory holds, which shows a partial or temporary file left behind.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Two nodes reached from a laptop, each with a directory `d` for one file.
fn big_file_nodes(mode: &str, extra: Vec<String>) -> (Home, Home) {
    let (laptop, pi) = (node("laptop"), node("pi"));
    fleet(&laptop, &[("pi", &pi, mode, extra)]);
    for home in [&laptop, &pi] {
        fs::create_dir(home.home().join("d")).unwrap();
    }
    (laptop, pi)
}

fn only_the_changed_blocks_of_a_big_file_are_sent() {
    let (laptop, pi) = big_file_nodes("node", vec![]);
    let tower = node("tower");
    fs::create_dir(tower.home().join("d")).unwrap();
    fleet(
        &laptop,
        &[
            ("pi", &pi, "node", vec![]),
            ("tower", &tower, "node", vec![]),
        ],
    );
    let mut rpc = laptop.caller();
    let old = data(BIG, 7);
    let edit = |at: usize| {
        let mut new = old.clone();
        new[at] ^= 1;
        new
    };
    let cut_short = old[..BIG - 3 * BLOCK].to_vec();
    let cut_at_a_block = old[..BIG - BIG % BLOCK].to_vec();
    let mut appended = old.clone();
    appended.extend_from_slice(&data(100_000, 8));
    let cases = [
        ("in the middle", edit(5_000_000), BLOCK),
        ("in the last block", edit(BIG - 1), BIG % BLOCK),
        ("appended", appended, BIG % BLOCK + 100_000),
        ("cut short", cut_short, 0),
        ("cut at a block", cut_at_a_block, 0),
    ];
    let (here, there, far) = (
        laptop.home().join("d/f"),
        pi.home().join("d/f"),
        tower.home().join("d/f"),
    );
    let ways = [
        ("~/d/f", "pi:~/d/f", &here, &there),
        ("pi:~/d/f", "~/d/f", &there, &here),
        ("pi:~/d/f", "tower:~/d/f", &there, &far),
    ];
    for (at, (what, new, sent)) in cases.iter().enumerate() {
        for (from, to, source, target) in ways {
            // Each direction takes the first case, and the others take turns.
            if at > 0 && ways[at % ways.len()].1 != to {
                continue;
            }
            fs::write(target, &old).unwrap();
            fs::write(source, new).unwrap();
            let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            fs::File::options()
                .write(true)
                .open(source)
                .unwrap()
                .set_modified(time)
                .unwrap();
            let args = json!({"from": from, "to": to});
            let mut dry_args = args.clone();
            dry_args["dry_run"] = json!(true);
            let dry = ok(&rpc.transfer(dry_args));
            assert_eq!(dry["bytes_sent"], *sent, "{what} {from} {to}: {dry}");
            assert!(fs::read(target).unwrap() == old);

            let (run, events) = rpc.watch("fs.transfer", args);
            let report = ok(&run);
            assert_eq!(report["bytes_sent"], *sent, "{what} {from} {to}: {report}");
            assert_eq!(report["files_sent"], 1, "{report}");
            assert!(report.get("resumed_from").is_none(), "{report}");
            assert!(fs::read(target).unwrap() == *new, "{what} {from} {to}");
            assert_eq!(fs::metadata(target).unwrap().modified().unwrap(), time);
            assert_eq!(names_in(target.parent().unwrap()), ["f"]);
            let last = &events
                .iter()
                .rfind(|event| event["params"]["kind"] == "progress")
                .unwrap()["params"]["data"];
            assert_eq!(last["bytes_done"], new.len(), "{last}");
            assert_eq!(last["bytes_total"], new.len(), "{last}");
        }
    }
    // Of a far longer old file only as much is read as the new one has: in blocks of this size a
    // file this long would not be compared at all.
    #[cfg(unix)]
    {
        fs::write(&here, edit(5_000_000)).unwrap();
        fs::write(&far, &old).unwrap();
        fs::File::options()
            .write(true)
            .open(&far)
            .unwrap()
            .set_len(5 << 30)
            .unwrap();
        let report = ok(&rpc.transfer(json!({"from": "~/d/f", "to": "tower:~/d/f"})));
        assert_eq!(report["bytes_sent"], BLOCK, "{report}");
        assert!(fs::read(&far).unwrap() == edit(5_000_000));
    }
    // A source is read twice, for its hash and its blocks at once and then for what is sent, whether
    // the old file has its size or another.
    for longer in [false, true] {
        fs::write(&there, edit(5_000_000)).unwrap();
        fs::write(&here, &old).unwrap();
        if longer {
            // Windows does not let one that may only append do that.
            let file = fs::File::options().write(true).open(&here).unwrap();
            file.set_len(2 * BIG as u64).unwrap();
        }
        let before = stream_lines(&pi).len();
        let report = ok(&rpc.transfer(json!({"from": "pi:~/d/f", "to": "~/d/f"})));
        assert_eq!(report["bytes_sent"], BLOCK, "{report}");
        let asked: Vec<Value> = stream_lines(&pi)[before..]
            .iter()
            .map(|line| line["tool"].clone())
            .collect();
        assert_eq!(asked, ["stream.stat", "stream.get_ranges"]);
    }
    // Both ends say what was asked of them, and by whom.
    let audit = stream_lines(&pi);
    for tool in ["stream.blocks", "stream.get_ranges", "stream.patch"] {
        assert!(
            audit
                .iter()
                .any(|line| line["tool"] == tool && line["args"]["path"] == "~/d/f"),
            "{tool}: {audit:?}"
        );
    }
}

/// Sets when `path` was changed last.
fn set_time(path: &Path, seconds: u64) {
    let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// A name, what the source and the destination hold under it, and how much of that is to be sent.
type InBothTrees<'a> = (&'a str, &'a [u8], Option<&'a [u8]>, usize);

fn only_the_changed_blocks_of_big_files_in_a_tree_are_sent() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    let (laptop, pi) = big_file_nodes("node", vec![]);
    let tower = node("tower");
    fs::create_dir(tower.home().join("d")).unwrap();
    fleet(
        &laptop,
        &[
            ("pi", &pi, "node", vec![]),
            ("tower", &tower, "node", vec![]),
        ],
    );
    let mut rpc = laptop.caller();
    let old = data(BIG, 7);
    let mut edited = old.clone();
    edited[5_000_000] ^= 1;
    let mut appended = old.clone();
    appended.extend_from_slice(&data(100_000, 8));
    let unlike = data(BIG, 9);
    let files: [InBothTrees<'_>; 7] = [
        ("a/edited.bin", &edited, Some(&old), BLOCK),
        ("log.bin", &appended, Some(&old), BIG % BLOCK + 100_000),
        // Only its time is another.
        ("touched.bin", &old, Some(&old), 0),
        ("unlike.bin", &unlike, Some(&old), BIG),
        ("new.bin", &unlike, None, BIG),
        ("a/small.txt", b"two", Some(b"one"), 3),
        ("skipped.log", &edited, Some(&old), 0),
    ];
    let whole: usize = files[..6].iter().map(|file| file.1.len()).sum();
    let sent: usize = files.iter().map(|file| file.3).sum();
    for (from, to, source, target) in [
        ("~/d", "pi:~/d", &laptop, &pi),
        ("pi:~/d", "~/d", &pi, &laptop),
        ("pi:~/d", "tower:~/d", &pi, &tower),
    ] {
        let (source, target) = (source.home().join("d"), target.home().join("d"));
        for root in [&source, &target] {
            fs::remove_dir_all(root).unwrap();
            fs::create_dir_all(root.join("a")).unwrap();
        }
        for (name, new, old, _) in &files {
            fs::write(source.join(name), new).unwrap();
            set_time(&source.join(name), 1_700_000_000);
            if let Some(old) = old {
                fs::write(target.join(name), old).unwrap();
                set_time(&target.join(name), 1_600_000_000);
            }
        }
        fs::write(target.join("extra.txt"), b"extra").unwrap();
        #[cfg(unix)]
        fs::set_permissions(source.join("log.bin"), fs::Permissions::from_mode(0o640)).unwrap();
        let args = json!({"from": from, "to": to, "exclude": ["*.log"], "delete": true});

        // A dry run only lists, so it cannot say how little of a file has changed.
        let mut dry_args = args.clone();
        dry_args["dry_run"] = json!(true);
        let before = stream_lines(&pi).len();
        let dry = ok(&rpc.transfer(dry_args));
        assert_eq!(dry["files_sent"], 6, "{dry}");
        assert_eq!(dry["bytes_sent"], whole, "{dry}");
        let asked: Vec<Value> = stream_lines(&pi)[before..]
            .iter()
            .map(|line| line["tool"].clone())
            .collect();
        assert_eq!(asked, ["stream.stat", "stream.manifest"]);

        let (run, events) = rpc.watch("fs.transfer", args.clone());
        let report = ok(&run);
        assert_eq!(report["files_sent"], 6, "{report}");
        assert_eq!(report["bytes_sent"], sent, "{report}");
        assert_eq!(report["deleted"], 1, "{report}");
        for (name, new, old, _) in &files {
            let holds = match name {
                &"skipped.log" => old.unwrap(),
                _ => new,
            };
            assert!(fs::read(target.join(name)).unwrap() == holds, "{name}");
        }
        assert_eq!(names_in(&target.join("a")), ["edited.bin", "small.txt"]);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(target.join("log.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        let progress: Vec<&Value> = events
            .iter()
            .filter(|event| event["params"]["kind"] == "progress")
            .map(|event| &event["params"]["data"])
            .collect();
        let done = |event: &Value| event["bytes_done"].as_u64().unwrap();
        assert!(progress.is_sorted_by_key(|event| done(event)));
        let last = progress.last().unwrap();
        assert_eq!(done(last), whole as u64, "{last}");
        assert_eq!(last["bytes_total"], whole, "{last}");
        assert_eq!(last["files_done"], 6, "{last}");

        let again = ok(&rpc.transfer(args));
        assert_eq!(again["files_sent"], 0, "{again}");
        assert_eq!(again["files_unchanged"], 6, "{again}");
    }
    // Both ends say which file was asked about, and by whom. With `exclude` the tree goes by where it
    // really is.
    let audit = stream_lines(&pi);
    let is_d = |path: &Value| Path::new(path.as_str().unwrap_or_default()).ends_with("d");
    for tool in ["stream.stat", "stream.get_ranges", "stream.patch"] {
        assert!(
            audit.iter().any(|line| line["tool"] == tool
                && is_d(&line["args"]["path"])
                && line["args"]["name"] == "a/edited.bin"),
            "{tool}: {audit:?}"
        );
    }

    // With the same size and time, only `checksum` notices, as ever.
    let (here, there) = (
        laptop.home().join("d/a/edited.bin"),
        pi.home().join("d/a/edited.bin"),
    );
    fs::write(&there, &old).unwrap();
    for path in [&here, &there] {
        set_time(path, 1_700_000_000);
    }
    let mut args = json!({"from": "~/d/a", "to": "pi:~/d/a"});
    assert_eq!(ok(&rpc.transfer(args.clone()))["files_sent"], 0);
    args["checksum"] = json!(true);
    let report = ok(&rpc.transfer(args));
    assert_eq!(report["bytes_sent"], BLOCK, "{report}");
    assert!(fs::read(&there).unwrap() == edited);

    // Only `replace` has an old file to use.
    set_time(&there, 1);
    let args = |mode: &str| json!({"from": "~/d/a", "to": "pi:~/d/a", "if_exists": mode});
    assert_eq!(refused(&rpc.transfer(args("fail")))["code"], "exists");
    assert_eq!(ok(&rpc.transfer(args("skip")))["files_skipped"], 2);
    let renamed = ok(&rpc.transfer(args("rename")));
    assert_eq!(renamed["bytes_sent"], BIG + 3, "{renamed}");
    assert!(pi.home().join("d/a/edited (2).bin").exists());
}

#[cfg(unix)]
fn move_away(home: &Path) {
    fs::rename(home.join("d/sub"), home.join("moved")).unwrap();
    std::os::unix::fs::symlink(home.join("moved"), home.join("d/sub")).unwrap();
}

/// Leaves beside `target` what an interrupted transfer of a file that begins with `start` does.
fn leave_part(home: &Home, target: &str, start: &[u8], size: usize, hash: legion_xfer::Hash) {
    let target = home.home().canonicalize().unwrap().join(target);
    fs::write(legion_xfer::part_path(&target).unwrap(), start).unwrap();
    legion_xfer::write_partial_meta_in_state(&home.state(), &target, size as u64, hash).unwrap();
}

/// A link that takes the place of a directory of the tree at any moment after it was listed.
#[cfg(unix)]
fn changed_blocks_in_a_tree_never_go_through_a_link() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    let hash = legion_xfer::hash::hash_bytes(&new);
    // With so much of it there already the rest is sent as it is, without ranges.
    let most = 33 * 1024 * 1024;
    for (to_pi, behaviour, resumed) in [
        (true, "moves-away-at stat with blocks", false),
        (true, "moves-away-at patch", false),
        (true, "moves-away-at put", true),
        (true, "moves-away-meanwhile", false),
        (true, "moves-away-meanwhile", true),
        (false, "moves-away-at stat with blocks", false),
        (false, "moves-away-at get_ranges", false),
        (false, "moves-away-at get", true),
    ] {
        let case = format!("{behaviour}, to pi: {to_pi}, resumed: {resumed}");
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        let (source, target, from, to) = match to_pi {
            true => (&laptop, &pi, "~/d", "pi:~/d"),
            false => (&pi, &laptop, "pi:~/d", "~/d"),
        };
        for (home, content) in [(source, &new), (target, &old)] {
            fs::create_dir(home.home().join("d/sub")).unwrap();
            fs::write(home.home().join("d/sub/f"), content).unwrap();
        }
        set_time(&target.home().join("d/sub/f"), 1);
        if resumed {
            leave_part(target, "d/sub/f", &new[..most], BIG, hash);
        }
        let run = transfer(&laptop, json!({"from": from, "to": to}), &[]);
        assert!(pi.home().join("moved/f").exists(), "{case}");
        // How that ends is up to the archive, as it is without any blocks.
        if to_pi {
            let error = refused(&run);
            assert!(error.to_string().contains("escapes"), "{case}: {error}");
            assert!(
                fs::read(pi.home().join("moved/f")).unwrap() == old,
                "{case}"
            );
            if behaviour == "moves-away-meanwhile" {
                assert_eq!(names_in(&pi.home().join("moved")), ["f"], "{case}");
            }
        } else {
            let report = ok(&run);
            assert_eq!(report["files_sent"], 0, "{case}: {report}");
            assert_eq!(report["bytes_sent"], 0, "{case}: {report}");
            assert_eq!(report["skipped"][0]["path"], "sub/f", "{case}: {report}");
            assert!(
                fs::read(laptop.home().join("d/sub/f")).unwrap() == old,
                "{case}"
            );
        }
    }
}

/// More files than are compared at once.
const TREE: [&str; 9] = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];

fn a_tree_of_many_files_sends_only_their_changed_blocks() {
    a_whole_tree_arrives(&TREE, &[("none", TREE.len() * BLOCK)]);
}

/// Then nobody asks about the rest either.
fn a_tree_is_packed_where_its_first_files_cannot_be_compared() {
    a_whole_tree_arrives(&TREE, &[("files-unreachable", TREE.len() * BIG)]);
}

/// All of them are tried, also after the first ones took too long.
fn a_tree_is_whole_where_its_changed_blocks_take_too_long() {
    a_whole_tree_arrives(&TREE, &[("patch-too-slow", TREE.len() * (BIG + BLOCK))]);
}

/// Also once the last one is sent, which comes after the first eight.
fn files_of_a_tree_that_did_arrive_still_count_when_another_did_not() {
    let sent = BIG + TREE.len() * BLOCK;
    a_whole_tree_arrives(&TREE, &[("says-not-ok-of-a", sent)]);
}

fn a_tree_is_whole_where_an_end_says_that_a_file_did_not_arrive() {
    let few = &TREE[..3];
    let all = few.len() * BIG;
    a_whole_tree_arrives(
        few,
        &[
            ("keeps-old-file", all),
            ("says-not-ok", all + few.len() * BLOCK),
        ],
    );
}

/// What goes wrong with one of the files `names` of a tree never leaves another out. With each
/// behaviour of the destination is how many bytes are sent.
fn a_whole_tree_arrives(names: &[&str], behaviours: &[(&str, usize)]) {
    let (old, new) = old_and_new();
    let all = names.len() * BIG;
    for &(behaviour, sent) in behaviours {
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        for name in names {
            fs::write(laptop.home().join("d").join(name), &new).unwrap();
            fs::write(pi.home().join("d").join(name), &old).unwrap();
            set_time(&pi.home().join("d").join(name), 1);
        }
        fs::write(pi.home().join("d/extra"), b"extra").unwrap();
        let args = json!({"from": "~/d", "to": "pi:~/d", "delete": true});
        let (run, events) = laptop.caller().watch("fs.transfer", args);
        let report = ok(&run);
        let mut progress = events.iter().rev();
        let last = progress.find(|event| event["params"]["kind"] == "progress");
        let last = &last.unwrap()["params"]["data"];
        assert_eq!(last["bytes_done"], all, "{behaviour}: {last}");
        assert_eq!(last["bytes_total"], all, "{behaviour}: {last}");
        assert_eq!(report["files_sent"], names.len(), "{behaviour}: {report}");
        assert_eq!(report["bytes_sent"], sent, "{behaviour}: {report}");
        assert_eq!(names_in(&pi.home().join("d")), names, "{behaviour}");
        for name in names {
            assert!(
                fs::read(pi.home().join("d").join(name)).unwrap() == new,
                "{behaviour} {name}"
            );
        }
    }
}

fn a_file_only_counts_as_sent_when_it_arrived_as_it_was_listed() {
    let (old, new) = old_and_new();
    // A single file has not arrived that an end says it kept, or did not say went well.
    for behaviour in ["keeps-old-file", "says-not-ok"] {
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        fs::write(laptop.home().join("d/f"), &new).unwrap();
        fs::write(pi.home().join("d/f"), &old).unwrap();
        let args = json!({"from": "~/d/f", "to": "pi:~/d/f"});
        let error = refused(&transfer(&laptop, args, &[]));
        assert_eq!(error["code"], "conflict", "{behaviour}");
    }

    // One that is no longer as it was listed is refused, as it is in an archive.
    for (behaviour, checksum) in [
        ("edited-after-listing", true),
        ("grown-after-listing", false),
    ] {
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        fs::write(pi.home().join("d/f"), &new).unwrap();
        fs::write(laptop.home().join("d/f"), &old).unwrap();
        set_time(&laptop.home().join("d/f"), 1);
        let args = json!({"from": "pi:~/d", "to": "~/d", "checksum": checksum});
        assert_eq!(
            refused(&transfer(&laptop, args, &[]))["code"],
            "failed",
            "{behaviour}"
        );
        assert!(
            fs::read(laptop.home().join("d/f")).unwrap() == old,
            "{behaviour}"
        );
    }

    // What an attempt with another version of the same size left is of no use.
    let (laptop, pi) = big_file_nodes("node", vec![]);
    fs::write(laptop.home().join("d/f"), &new).unwrap();
    fs::write(pi.home().join("d/f"), &old).unwrap();
    set_time(&pi.home().join("d/f"), 1);
    let other = data(BIG, 9);
    let hash = legion_xfer::hash::hash_bytes(&other);
    leave_part(&pi, "d/f", &other[..4 * 1024 * 1024], BIG, hash);
    let args = json!({"from": "~/d", "to": "pi:~/d"});
    let report = ok(&transfer(&laptop, args, &[]));
    assert_eq!(report["bytes_sent"], BLOCK, "{report}");
    assert!(fs::read(pi.home().join("d/f")).unwrap() == new);
}

/// The file itself can become a link at any of these moments, too. What that leads to is not the
/// tree's: it is neither read as the source nor as the old version of a file.
#[cfg(unix)]
fn a_file_of_a_tree_that_becomes_a_link_is_not_followed() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    let hash = legion_xfer::hash::hash_bytes(&new);
    for (to_pi, op, resumed) in [
        (true, "stat with blocks", false),
        (true, "patch", false),
        (true, "put", true),
        (false, "stat with blocks", false),
        (false, "get_ranges", false),
        (false, "get", true),
    ] {
        let case = format!("{op}, to pi: {to_pi}, resumed: {resumed}");
        let (laptop, pi) = big_file_nodes("evil", vec![format!("becomes-a-link-at {op}")]);
        let (source, target, from, to) = match to_pi {
            true => (&laptop, &pi, "~/d", "pi:~/d"),
            false => (&pi, &laptop, "pi:~/d", "~/d"),
        };
        for (home, content) in [(source, &new), (target, &old)] {
            fs::create_dir(home.home().join("d/sub")).unwrap();
            fs::write(home.home().join("d/sub/f"), content).unwrap();
        }
        set_time(&target.home().join("d/sub/f"), 1);
        if resumed {
            leave_part(target, "d/sub/f", &new[..33 * 1024 * 1024], BIG, hash);
        }
        let run = transfer(&laptop, json!({"from": from, "to": to}), &[]);
        let arrived = target.home().join("d/sub/f");
        if to_pi {
            // The link is replaced, as by an archive.
            assert_eq!(ok(&run)["files_sent"], 1, "{case}");
            assert!(fs::symlink_metadata(&arrived).unwrap().is_file(), "{case}");
            assert!(fs::read(&arrived).unwrap() == new, "{case}");
            assert!(
                fs::read(pi.home().join("moved/f")).unwrap() == old,
                "{case}"
            );
        } else {
            // An archive has a link for it then, which is not what was listed.
            refused(&run);
            assert!(fs::read(&arrived).unwrap() == old, "{case}");
        }
    }
}

/// On Unix a backslash is a character like any other, also at the end of the name of a tree.
#[cfg(unix)]
fn a_tree_whose_name_ends_in_a_backslash_is_not_taken_for_another() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    let (laptop, pi) = big_file_nodes("node", vec![]);
    for (source, target, from, to) in [
        (&laptop, &pi, r"~/d/t\", r"pi:~/d/t\"),
        (&pi, &laptop, r"pi:~/d/t\", r"~/d/t\"),
    ] {
        for (home, content) in [(source, &new), (target, &old)] {
            let dir = home.home().join("d");
            fs::create_dir_all(dir.join(r"t\")).unwrap();
            fs::write(dir.join(r"t\/f"), content).unwrap();
            // What the two together are when the backslash is taken for a separator.
            fs::write(dir.join(r"t\f"), b"another file").unwrap();
            fs::create_dir_all(dir.join("t")).unwrap();
            fs::write(dir.join("t/f"), b"another file").unwrap();
        }
        set_time(&target.home().join(r"d/t\/f"), 1);
        let report = ok(&transfer(&laptop, json!({"from": from, "to": to}), &[]));
        assert_eq!(report["bytes_sent"], BLOCK, "{from}: {report}");
        let dir = target.home().join("d");
        assert!(fs::read(dir.join(r"t\/f")).unwrap() == new, "{from}");
        for other in [r"t\f", "t/f"] {
            assert_eq!(
                fs::read(dir.join(other)).unwrap(),
                b"another file",
                "{from}"
            );
        }
    }
}

/// Every file compared costs connections and two readings, for nothing where all are written anew.
fn files_of_a_tree_that_share_nothing_are_soon_no_longer_compared() {
    let (laptop, pi) = big_file_nodes("node", vec![]);
    let size = 33 * 1024 * 1024;
    let edit = |old: &[u8]| {
        let mut new = old.to_vec();
        new[5_000_000] ^= 1;
        new
    };
    // It comes last in the listing and is compared first, as the biggest.
    let big = data(BIG, 7);
    let (mut new, old) = (data(size, 1), data(size, 2));
    let compared = || {
        stream_lines(&pi)
            .iter()
            .filter(|line| line["tool"] == "stream.stat" && line["args"]["blocks"] == true)
            .count()
    };
    let args = json!({"from": "~/d", "to": "pi:~/d"});
    // One that is too small to save enough is not even compared.
    let small = &old[..20 * 1024 * 1024];
    fs::write(laptop.home().join("d/small"), edit(small)).unwrap();
    fs::write(pi.home().join("d/small"), small).unwrap();
    set_time(&pi.home().join("d/small"), 1);
    let report = ok(&transfer(&laptop, args.clone(), &[]));
    assert_eq!(report["bytes_sent"], small.len(), "{report}");
    assert_eq!(compared(), 0);

    let unlike = 16;
    for at in 0..unlike {
        // Some share a third of it, which does not pay for connections of their own either.
        if at == unlike / 2 {
            new[..size / 3].fill(0);
        }
        fs::write(laptop.home().join(format!("d/{at:02}")), &new).unwrap();
        let old = fs::File::create(pi.home().join(format!("d/{at:02}"))).unwrap();
        old.set_len(size as u64).unwrap();
    }
    // One among the second eight does not start the count anew.
    for (name, new, old) in [("z", &edit(&big), &big), ("08a", &edit(&old), &old)] {
        fs::write(laptop.home().join("d").join(name), new).unwrap();
        fs::write(pi.home().join("d").join(name), old).unwrap();
    }
    for name in names_in(&pi.home().join("d")) {
        set_time(&pi.home().join("d").join(name), 1);
    }
    let report = ok(&transfer(&laptop, args, &[]));
    assert_eq!(report["files_sent"], unlike + 3, "{report}");
    let sent = 2 * BLOCK + small.len() + unlike * size;
    assert_eq!(report["bytes_sent"], sent, "{report}");
    // Two share much, so the first eight are not enough, and the next eight are compared at once too.
    assert_eq!(compared(), 16);
}

/// A listing does not name the partial file, so nobody else would remove it.
fn a_deleted_file_takes_its_partial_file_along() {
    let (laptop, pi) = big_file_nodes("node", vec![]);
    let sub = pi.home().join("d/sub");
    fs::create_dir(&sub).unwrap();
    let content = data(1000, 7);
    let hash = legion_xfer::hash::hash_bytes(&content);
    let args = json!({"from": "~/d", "to": "pi:~/d", "delete": true});
    fs::write(sub.join("f"), b"old").unwrap();
    leave_part(&pi, "d/sub/f", &content[..500], 1000, hash);

    // One that another transfer is writing stays, and its directory with it.
    let target = pi.home().canonicalize().unwrap().join("d/sub/f");
    let lock = legion_xfer::part_lock_state_path(&pi.state(), &target);
    let held = legion_xfer::try_lock_state_file(&lock).unwrap().unwrap();
    let report = ok(&transfer(&laptop, args.clone(), &[]));
    assert_eq!(report["deleted"], 1, "{report}");
    assert_eq!(report["skipped"][0]["path"], "sub", "{report}");
    assert_eq!(names_in(&sub), ["f.legion-part"]);
    drop(held);

    fs::write(sub.join("f"), b"old").unwrap();
    let report = ok(&transfer(&laptop, args.clone(), &[]));
    assert_eq!(report["deleted"], 2, "{report}");
    assert_eq!(report["skipped"], json!([]), "{report}");
    assert!(!sub.exists());

    // One that this node has no record of is somebody's file, whatever its name, and so is one that
    // took the place of a partial file there is a record of.
    for (recorded, moved) in [(false, false), (true, false), (true, true)] {
        let _ = fs::remove_dir_all(&sub);
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("f"), b"old").unwrap();
        let part = sub.join("f.legion-part");
        if recorded {
            leave_part(&pi, "d/sub/f", &content[..500], 1000, hash);
            match moved {
                true => fs::rename(&part, pi.home().join("aside")).unwrap(),
                // The new one may even get the number of the one that is gone.
                false => fs::remove_file(&part).unwrap(),
            }
        }
        fs::write(&part, b"mine").unwrap();
        let report = ok(&transfer(&laptop, args.clone(), &[]));
        assert_eq!(report["deleted"], 1, "{report}");
        assert_eq!(names_in(&sub), ["f.legion-part"]);
        assert_eq!(fs::read(&part).unwrap(), b"mine");
    }
}

#[cfg(feature = "move-between-places")]
fn a_moved_tree_sends_changed_blocks_and_removes_what_arrived() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    for (behaviour, sent) in [("none", BLOCK), ("old-file-changes", BIG + BLOCK)] {
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        fs::write(laptop.home().join("d/f"), &new).unwrap();
        fs::write(laptop.home().join("d/small"), b"two").unwrap();
        fs::write(pi.home().join("d/f"), &old).unwrap();
        let report = ok(&transfer(
            &laptop,
            json!({"from": "~/d", "to": "pi:~/d", "move": true}),
            &[],
        ));
        assert_eq!(report["bytes_sent"], sent + 3, "{behaviour}: {report}");
        // The directory itself is the third.
        assert_eq!(report["source_removed"], 3, "{behaviour}: {report}");
        assert!(!laptop.home().join("d").exists(), "{behaviour}");
        assert!(fs::read(pi.home().join("d/f")).unwrap() == new);
        assert_eq!(names_in(&pi.home().join("d")), ["f", "small"]);
    }

    // Where the source cannot be told from the destination no file is sent ahead of that either.
    let (laptop, pi) = big_file_nodes("few-probed", vec!["0".to_owned()]);
    fs::create_dir(pi.home().join("d/sub")).unwrap();
    fs::write(pi.home().join("d/f"), &new).unwrap();
    fs::write(laptop.home().join("d/f"), &old).unwrap();
    let args = json!({"from": "pi:~/d", "to": "~/d", "move": true});
    let error = refused(&transfer(&laptop, args, &[]));
    assert!(
        error.to_string().contains("could not be checked"),
        "{error}"
    );
    assert!(fs::read(pi.home().join("d/f")).unwrap() == new);
    assert!(fs::read(laptop.home().join("d/f")).unwrap() == old);
}

fn a_big_file_is_sent_whole_where_its_blocks_cannot_be_used() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;

    // A peer that does not know the operation, or does not say that it does, in both directions.
    for older in ["before-blocks", "legacy-v1"] {
        let (laptop, pi) = big_file_nodes(older, vec![]);
        let mut rpc = laptop.caller();
        let (here, there) = (laptop.home().join("d/f"), pi.home().join("d/f"));
        for (from, to, source, target) in [
            ("~/d/f", "pi:~/d/f", &here, &there),
            ("pi:~/d/f", "~/d/f", &there, &here),
        ] {
            fs::write(source, &new).unwrap();
            fs::write(target, &old).unwrap();
            let report = ok(&rpc.transfer(json!({"from": from, "to": to})));
            assert_eq!(report["bytes_sent"], BIG, "{older}: {report}");
            assert!(fs::read(target).unwrap() == new, "{older}");

            fs::write(target, &old).unwrap();
            set_time(target, 1);
            let (from, to) = (from.trim_end_matches("/f"), to.trim_end_matches("/f"));
            let report = ok(&rpc.transfer(json!({"from": from, "to": to})));
            assert_eq!(report["bytes_sent"], BIG, "{older}: {report}");
            assert!(fs::read(target).unwrap() == new, "{older}");
        }
        // Two each time, to look and to send, and for a tree one more, to list it: blocks are not
        // asked about by themselves, nor any file of a tree.
        if older == "before-blocks" {
            let connections = fs::read_to_string(pi.home().join("connections")).unwrap();
            assert_eq!(connections, "..........");
        }
    }

    let (laptop, pi) = big_file_nodes("node", vec![]);
    let mut rpc = laptop.caller();
    let (here, there) = (laptop.home().join("d/f"), pi.home().join("d/f"));
    fs::write(&here, &new).unwrap();
    // `if_exists` decides as ever: only `replace` touches the old file, and so only it uses it.
    fs::write(&there, &old).unwrap();
    let args = |mode: &str| json!({"from": "~/d/f", "to": "pi:~/d/f", "if_exists": mode});
    assert_eq!(refused(&rpc.transfer(args("fail")))["code"], "exists");
    assert_eq!(ok(&rpc.transfer(args("skip")))["files_skipped"], 1);
    let renamed = ok(&rpc.transfer(args("rename")));
    assert_eq!(renamed["bytes_sent"], BIG, "{renamed}");
    assert!(fs::read(pi.home().join("d/f (2)")).unwrap() == new);
    assert!(fs::read(&there).unwrap() == old);
    fs::remove_file(pi.home().join("d/f (2)")).unwrap();

    // Nothing in common, or too little.
    let mut mostly_new = data(BIG, 9);
    mostly_new[..2 * 1024 * 1024].copy_from_slice(&new[..2 * 1024 * 1024]);
    for other in [data(BIG, 9), mostly_new] {
        fs::write(&there, other).unwrap();
        let report = ok(&rpc.transfer(args("replace")));
        assert_eq!(report["bytes_sent"], BIG, "{report}");
        assert!(fs::read(&there).unwrap() == new);
    }

    // A small file, a file within one machine, and a link, which is replaced and not followed.
    let size = 5 * 1024 * 1024;
    fs::write(&here, &new[..size]).unwrap();
    fs::write(&there, &old[..size]).unwrap();
    let small = ok(&rpc.transfer(args("replace")));
    assert_eq!(small["bytes_sent"], size, "{small}");
    assert!(fs::read(&there).unwrap() == new[..size]);
    fs::write(&here, &new).unwrap();
    fs::write(laptop.home().join("d/copy"), &old).unwrap();
    let local = ok(&rpc.transfer(json!({"from": "~/d/f", "to": "~/d/copy"})));
    assert_eq!(local["bytes_sent"], BIG, "{local}");
    assert!(fs::read(laptop.home().join("d/copy")).unwrap() == new);
    #[cfg(unix)]
    {
        let real = pi.home().join("real");
        fs::write(&real, &old).unwrap();
        fs::remove_file(&there).unwrap();
        std::os::unix::fs::symlink(&real, &there).unwrap();
        let linked = ok(&rpc.transfer(args("replace")));
        assert_eq!(linked["bytes_sent"], BIG, "{linked}");
        assert!(fs::symlink_metadata(&there).unwrap().is_file());
        assert!(fs::read(&real).unwrap() == old);
        assert!(fs::read(&there).unwrap() == new);
    }
    assert_eq!(names_in(&pi.home().join("d")), ["f"]);
}

/// A big file, and the same with one block changed.
fn old_and_new() -> (Vec<u8>, Vec<u8>) {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    (old, new)
}

/// What an honest end tells of the blocks of a file with these bytes.
fn block_hashes(bytes: &[u8]) -> String {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("f");
    fs::write(&path, bytes).unwrap();
    legion_xfer::blocks::FileBlocks::read(&path, BLOCK as u64, u64::MAX)
        .unwrap()
        .hashes
}

fn changed_blocks_are_never_taken_on_a_peers_word() {
    let whole = BIG as u64;
    arrives_from_a_sender_to(&[
        ("blocks-too-few", whole),
        ("blocks-garbled", whole),
        ("blocks-other-size", whole),
        ("blocks-other-file", whole),
        // Says it has the new file already, so nothing is sent at first.
        ("blocks-all-equal", whole),
    ]);
}

fn changed_blocks_are_done_without_where_a_peer_does_not_tell_them() {
    let whole = BIG as u64;
    arrives_from_a_sender_to(&[
        ("blocks-denied", whole),
        ("blocks-cut-short", whole),
        // Only the list that comes with the hash is missing, and is asked for by itself.
        ("blocks-closed", BLOCK as u64),
        ("blocks-unreachable", BLOCK as u64),
    ]);
}

fn changed_blocks_that_do_not_get_across_are_followed_by_the_whole_file() {
    let whole = BIG as u64;
    arrives_from_a_sender_to(&[
        ("ranges-closed", whole),
        ("patch-timeout", whole),
        ("old-file-changes", whole + BLOCK as u64),
        ("loses-read", whole),
        // The old file changes, but not before 76 blocks of it were copied: they are continued,
        // turn out not to be the new file's, and then everything is sent.
        ("old-file-changes-and-stops", 2 * whole - 75 * BLOCK as u64),
    ]);
}

/// The new file arrives at a destination with each of these behaviours, by itself and in a tree.
/// With each is how many bytes are sent.
fn arrives_from_a_sender_to(behaviours: &[(&str, u64)]) {
    let (old, new) = old_and_new();
    let whole = BIG as u64;
    let lie = block_hashes(&new);
    for &(behaviour, sent) in behaviours {
        for name in ["d/f", "d"] {
            let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
            fs::write(pi.home().join("lie.txt"), &lie).unwrap();
            fs::write(laptop.home().join("d/f"), &new).unwrap();
            fs::write(pi.home().join("d/f"), &old).unwrap();
            set_time(&pi.home().join("d/f"), 1);
            for home in [&laptop, &pi] {
                home.write_config(
                    "policy.toml",
                    "[principals.mover]\nrole = \"both\"\n\n[roles.both]\nallow = [\"effect:read\", \"effect:write\"]\n",
                );
            }
            let report = ok(&transfer(
                &laptop,
                json!({"from": format!("~/{name}"), "to": format!("pi:~/{name}")}),
                &["--as", "mover"],
            ));
            // In a tree the whole file is packed, and what an attempt left goes.
            let sent = if name == "d" && behaviour == "old-file-changes-and-stops" {
                whole + BLOCK as u64
            } else {
                sent
            };
            assert_eq!(report["bytes_sent"], sent, "{behaviour} {name}: {report}");
            assert_eq!(report["files_sent"], 1, "{behaviour} {name}: {report}");
            assert!(
                fs::read(pi.home().join("d/f")).unwrap() == new,
                "{behaviour} {name}"
            );
            assert_eq!(names_in(&pi.home().join("d")), ["f"], "{behaviour} {name}");
        }
    }
}

/// Neither does one that may no longer write.
fn a_transfer_of_changed_blocks_that_is_stopped_does_not_start_over() {
    let (old, new) = old_and_new();
    for (behaviour, code) in [("patch-cancelled", "cancelled"), ("loses-write", "denied")] {
        for name in ["d/f", "d"] {
            let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
            fs::write(laptop.home().join("d/f"), &new).unwrap();
            fs::write(pi.home().join("d/f"), &old).unwrap();
            set_time(&pi.home().join("d/f"), 1);
            for home in [&laptop, &pi] {
                home.write_config(
                    "policy.toml",
                    "[principals.mover]\nrole = \"both\"\n\n[roles.both]\nallow = [\"effect:read\", \"effect:write\"]\n",
                );
            }
            let run = transfer(
                &laptop,
                json!({"from": format!("~/{name}"), "to": format!("pi:~/{name}")}),
                &["--as", "mover"],
            );
            assert_eq!(refused(&run)["code"], code, "{behaviour} {name}");
            assert!(
                fs::read(pi.home().join("d/f")).unwrap() == old,
                "{behaviour} {name}"
            );
        }
    }
}

/// A source that lies, or whose file changes, never gets a wrong file put in place.
fn changed_blocks_are_never_taken_on_the_word_of_a_source() {
    let (old, new) = old_and_new();
    let whole = BIG as u64;
    for (behaviour, arrives) in [
        ("blocks-all-equal", true),
        ("ranges-closed", true),
        ("source-changes", false),
    ] {
        let (laptop, pi) = big_file_nodes("evil", vec![behaviour.to_owned()]);
        fs::write(pi.home().join("lie.txt"), block_hashes(&old)).unwrap();
        fs::write(pi.home().join("d/f"), &new).unwrap();
        fs::write(laptop.home().join("d/f"), &old).unwrap();
        let run = transfer(&laptop, json!({"from": "pi:~/d/f", "to": "~/d/f"}), &[]);
        let kept = fs::read(laptop.home().join("d/f")).unwrap();
        if arrives {
            assert_eq!(ok(&run)["bytes_sent"], whole);
            assert!(kept == new, "{behaviour}");
        } else {
            assert_eq!(refused(&run)["code"], "conflict");
            assert!(kept == old, "{behaviour}");
        }
        assert_eq!(names_in(&laptop.home().join("d")), ["f"], "{behaviour}");
    }
    // In a tree, a file that changes is sent as it is by then, as every other one is.
    let (laptop, pi) = big_file_nodes("evil", vec!["source-changes".to_owned()]);
    fs::write(pi.home().join("d/f"), &new).unwrap();
    fs::write(laptop.home().join("d/f"), &old).unwrap();
    set_time(&laptop.home().join("d/f"), 1);
    let report = ok(&transfer(
        &laptop,
        json!({"from": "pi:~/d", "to": "~/d"}),
        &[],
    ));
    assert_eq!(report["bytes_sent"], whole + BLOCK as u64, "{report}");
    let changed = fs::read(pi.home().join("d/f")).unwrap();
    assert!(changed != new);
    assert!(fs::read(laptop.home().join("d/f")).unwrap() == changed);
}

fn an_interrupted_transfer_of_changed_blocks_goes_on_with_them() {
    for name in ["d/f", "d"] {
        let dir = node("markers");
        let marker = dir.home().join("cut");
        let limit = BLOCK + 1000;
        let (laptop, pi) = big_file_nodes(
            "cut",
            vec![marker.to_string_lossy().into_owned(), limit.to_string()],
        );
        let old = data(BIG, 7);
        let mut new = old.clone();
        for at in [1, 10, 80] {
            new[at * BLOCK] ^= 1;
        }
        fs::write(laptop.home().join("d/f"), &new).unwrap();
        fs::write(pi.home().join("d/f"), &old).unwrap();
        set_time(&pi.home().join("d/f"), 1);
        let args = json!({"from": format!("~/{name}"), "to": format!("pi:~/{name}")});

        refused(&transfer(&laptop, args.clone(), &[]));
        assert!(marker.exists());
        // The old file is whole, and beside it is what any interrupted transfer leaves, no more.
        assert!(fs::read(pi.home().join("d/f")).unwrap() == old);
        assert_eq!(names_in(&pi.home().join("d")), ["f", "f.legion-part"]);
        let done = 10 * BLOCK + 1000;
        assert!(fs::read(pi.home().join("d/f.legion-part")).unwrap() == new[..done]);

        let report = ok(&transfer(&laptop, args, &[]));
        if name == "d/f" {
            assert_eq!(report["resumed_from"], done, "{report}");
        }
        assert_eq!(report["bytes_sent"], 2 * BLOCK - 1000, "{report}");
        assert!(fs::read(pi.home().join("d/f")).unwrap() == new);
        assert_eq!(names_in(&pi.home().join("d")), ["f"]);
    }
}

fn a_cancelled_transfer_leaves_nothing_half_written_under_a_final_name() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "slow", vec![])]);
    fs::write(laptop.home().join("huge.bin"), data(24 * 1024 * 1024, 5)).unwrap();
    let tree = laptop.home().join("tree");
    fs::create_dir_all(&tree).unwrap();
    for at in 0..4 {
        fs::write(
            tree.join(format!("part{at}.bin")),
            data(6 * 1024 * 1024, at),
        )
        .unwrap();
    }

    for (id, from, to) in [
        ("file", "~/huge.bin", "pi:~/huge.bin"),
        ("tree", "~/tree", "pi:~/tree"),
    ] {
        let mut rpc = laptop.session(&[]);
        rpc.send_json(&json!({"jsonrpc": "2.0", "id": id, "method": "call", "params": {"tool": "fs.transfer", "args": {"from": from, "to": to}}}));
        // Wait until bytes are moving.
        loop {
            let message = rpc.next();
            if message["method"] == "event" && message["params"]["kind"] == "progress" {
                assert!(message["params"]["data"]["bytes_total"].as_u64().unwrap() > 0);
                break;
            }
            assert!(
                message.get("id").is_none(),
                "the transfer ended before it could be cancelled: {message}"
            );
        }
        let started = Instant::now();
        rpc.send_json(
            &json!({"jsonrpc": "2.0", "id": "stop", "method": "cancel", "params": {"id": id}}),
        );
        let (reply, _) = rpc.reply_to(&json!(id));
        // Left alone, the slowed transfer goes on for half a minute.
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        let error = &reply["error"]["data"];
        assert_eq!(error["code"], "cancelled", "{reply}");
        assert!(
            error["details"]["bytes_sent"].as_u64().unwrap() > 0,
            "{reply}"
        );
        assert_eq!(error["details"]["deleted"], 0, "{reply}");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("not what the destination confirmed"),
            "{reply}"
        );
        assert_eq!(rpc.finish(), 0);
    }
    // Both ends were waited for before the reply. Whatever has its final name by then (a part
    // that finished before the cancel came) is whole and right; nothing is half written under one.
    let names: Vec<(PathBuf, String)> = fs::read_dir(pi.home())
        .unwrap()
        .chain(fs::read_dir(pi.home().join("tree")).into_iter().flatten())
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.path(),
                entry.file_name().to_string_lossy().into_owned(),
            )
        })
        .collect();
    for (path, name) in &names {
        if name == "huge.bin" {
            assert_eq!(fs::read(path).unwrap(), data(24 * 1024 * 1024, 5), "{name}");
        }
        if let Some(at) = name
            .strip_prefix("part")
            .and_then(|rest| rest.strip_suffix(".bin"))
        {
            let seed: u64 = at.parse().unwrap();
            assert_eq!(
                fs::read(path).unwrap(),
                data(6 * 1024 * 1024, seed),
                "{name}"
            );
        }
    }
    let audit = laptop.audit();
    assert!(
        audit
            .iter()
            .any(|e| e["tool"] == "fs.transfer" && e["outcome"] == "cancelled"),
        "{audit:?}"
    );
}

const POLICY: &str = r#"
[principals."agent:x"]
role = "confined"

[principals.reader]
role = "observer"

[principals.writer]
role = "keeper"

[roles.confined]
allow = ["effect:read", "effect:write"]
paths = ["~/projects"]

[roles.observer]
allow = ["effect:read"]

[roles.keeper]
allow = ["effect:read", "effect:write"]
"#;

/// However short ago this node, which is the destination, last said something to itself.
#[cfg(unix)]
fn a_cancelled_download_leaves_the_old_file() {
    let old = data(BIG, 7);
    let mut new = old.clone();
    new[5_000_000] ^= 1;
    std::thread::scope(|scope| {
        // With nothing of the old file in common it is sent whole.
        for (what, old, delay) in [
            ("whole", data(BIG, 9), "150"),
            ("whole", data(BIG, 9), "500"),
            ("blocks", old, "500"),
        ] {
            let new = &new;
            scope.spawn(move || {
                let (laptop, pi) = big_file_nodes("node", vec![]);
                let (here, there) = (laptop.home().join("d/f"), pi.home().join("d/f"));
                let partial = laptop.home().join("d/f.legion-part");
                fs::write(&there, new).unwrap();
                // On a slow machine the signal can come too late, and is then sent again. Where the
                // old file is replaced all the same, that never helps.
                let deadline = Instant::now() + PATIENCE;
                loop {
                    let _ = fs::remove_file(&partial);
                    fs::write(&here, &old).unwrap();
                    let args = ["fs.transfer", "from=pi:~/d/f", "to=~/d/f", "--json"];
                    let mut command = laptop.command(&args);
                    command.env("LEGION_TEST_PUT_PLACE_DELAY_MS", delay);
                    let mut copy = command.stdout(Stdio::null()).spawn().unwrap();
                    wait_until("everything has arrived", || {
                        fs::metadata(&partial).is_ok_and(|meta| meta.len() == BIG as u64)
                            || fs::read(&here).unwrap() == *new
                    });
                    let _ = Command::new("kill")
                        .args(["-INT", &copy.id().to_string()])
                        .status();
                    let cancelled = !copy.wait().unwrap().success();
                    if cancelled && fs::read(&here).unwrap() == old {
                        break;
                    }
                    assert!(Instant::now() < deadline, "{what}, {delay} ms");
                }

                let report = ok(&transfer(
                    &laptop,
                    json!({"from": "pi:~/d/f", "to": "~/d/f"}),
                    &[],
                ));
                assert_eq!(report["resumed_from"], BIG, "{what}, {delay} ms: {report}");
                assert!(fs::read(&here).unwrap() == *new, "{what}, {delay} ms");
            });
        }
    });
}

fn each_end_applies_its_own_policy_and_says_which_machine_refused() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    // On this node every principal may transfer anything; pi decides for itself.
    laptop.write_config(
        "policy.toml",
        "[principals.\"agent:x\"]\nrole = \"mover\"\n[principals.reader]\nrole = \"mover\"\n[principals.writer]\nrole = \"mover\"\n[roles.mover]\nallow = [\"effect:read\", \"effect:write\"]\n",
    );
    pi.write_config("policy.toml", POLICY);
    fs::write(laptop.home().join("a.txt"), data(2 * 1024 * 1024, 8)).unwrap();
    fs::create_dir_all(pi.home().join("secret")).unwrap();
    fs::write(pi.home().join("secret/key.txt"), b"k").unwrap();
    let mut laptop_rpc = laptop.caller();

    // The destination confines agent:x to ~/projects.
    let error = refused(&laptop_rpc.transfer_as(
        "agent:x",
        json!({"from": "~/a.txt", "to": "pi:~/outside.txt"}),
    ));
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(error["machine"], "pi");
    assert!(
        error["message"].as_str().unwrap().contains("confines"),
        "{error}"
    );
    assert!(!pi.home().join("outside.txt").exists());
    ok(&laptop_rpc.transfer_as(
        "agent:x",
        json!({"from": "~/a.txt", "to": "pi:~/projects/inside.txt"}),
    ));
    let put = stream_lines(&pi)
        .into_iter()
        .find(|e| e["tool"] == "stream.put")
        .unwrap();
    assert_eq!(put["principal"], "agent:x");

    // A role without write may look but not put.
    let error = refused(&laptop_rpc.transfer_as(
        "reader",
        json!({"from": "~/a.txt", "to": "pi:~/projects/r.txt"}),
    ));
    assert_eq!(error["code"], "denied");
    assert_eq!(error["machine"], "pi");
    assert!(
        error["message"].as_str().unwrap().contains("fs.write"),
        "{error}"
    );
    let error = refused(&laptop_rpc.transfer_as(
        "reader",
        json!({"from": "~/projects", "to": "pi:~/projects/tree"}),
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("denied"), Some("pi")),
        "{error}"
    );

    // The source refuses too: agent:x may not read outside its paths on pi.
    let error = refused(&laptop_rpc.transfer_as(
        "agent:x",
        json!({"from": "pi:~/secret/key.txt", "to": "~/key.txt"}),
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("denied"), Some("pi")),
        "{error}"
    );
    assert!(!laptop.home().join("key.txt").exists());
    let error = refused(
        &laptop_rpc.transfer_as("agent:x", json!({"from": "pi:~/secret", "to": "~/stolen"})),
    );
    assert_eq!(error["machine"], "pi", "{error}");

    // Legion's own configuration is admin's, whatever a role may write elsewhere.
    let target = format!(
        "pi:{}",
        config_of(&pi).join("policy.toml").to_string_lossy()
    );
    let error =
        refused(&laptop_rpc.transfer_as("writer", json!({"from": "~/a.txt", "to": target})));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("denied"), Some("pi")),
        "{error}"
    );
    assert!(
        error["message"].as_str().unwrap().contains("configuration"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(config_of(&pi).join("policy.toml")).unwrap(),
        POLICY
    );

    // This node's own policy holds for its local end the same way: agent:x may transfer here,
    // but not write a file.
    laptop.write_config(
        "policy.toml",
        "[principals.\"agent:x\"]\nrole = \"fetcher\"\n[roles.fetcher]\nallow = [\"effect:read\", \"fs.transfer\"]\n",
    );
    let error = refused(&laptop_rpc.transfer_as(
        "agent:x",
        json!({"from": "pi:~/projects/inside.txt", "to": "~/here.txt"}),
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("denied"), Some("laptop")),
        "{error}"
    );
    assert!(!laptop.home().join("here.txt").exists());
    let local = stream_lines(&laptop);
    assert!(
        local
            .iter()
            .any(|e| e["outcome"] == "denied" && e["principal"] == "agent:x"),
        "{local:?}"
    );
}

fn a_stream_that_fails_early_never_leaves_the_other_side_waiting() {
    let pi = node("pi");
    pi.write_config("policy.toml", POLICY);
    // A receiver that refuses answers and exits while the sender still has megabytes to send.
    for header in [
        json!({"op": "put", "path": "~/projects/x.bin", "size": 64 << 20, "hash": format!("blake3:{}", "0".repeat(64)), "as": "reader", "protocol": 1}),
        json!({"op": "unpack", "root": "~/projects/x", "entries": [], "as": "reader", "protocol": 1}),
    ] {
        let mut child = pi
            .command(&["stream"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let writer = std::thread::spawn(move || {
            writeln!(stdin, "{header}").unwrap();
            let chunk = vec![0u8; 1 << 20];
            for _ in 0..64 {
                if stdin.write_all(&chunk).is_err() {
                    return false;
                }
            }
            true
        });
        let started = Instant::now();
        let output = child.wait_with_output().unwrap();
        assert!(started.elapsed() < PATIENCE);
        assert_eq!(output.status.code(), Some(1));
        let reply: Value = first_reply(&output.stdout);
        assert_eq!(reply["error"]["code"], "denied", "{reply}");
        assert_eq!(reply["error"]["machine"], "pi");
        assert!(String::from_utf8_lossy(&output.stderr).contains("legion stream:"));
        assert!(
            !writer.join().unwrap(),
            "the sender should have found the pipe closed"
        );
    }
    // A source that cannot send says so at once.
    let run = run_bounded(&pi, &["stream"]);
    assert_eq!(run.code, 1);
    let missing = pi
        .command(&["stream"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut missing = missing;
    writeln!(
        missing.stdin.take().unwrap(),
        "{}",
        json!({"op": "get", "path": "~/none.bin", "protocol": 1})
    )
    .unwrap();
    let output = missing.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("not_found"));

    // Through fs.transfer: a destination that refuses while the source is ready to send ends the
    // call promptly, with both pipes closed.
    let laptop = node("laptop");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    laptop.write_config("policy.toml", "[principals.reader]\nrole = \"mover\"\n[roles.mover]\nallow = [\"effect:read\", \"effect:write\"]\n");
    fs::write(laptop.home().join("large.bin"), data(32 * 1024 * 1024, 11)).unwrap();
    let started = Instant::now();
    let error = refused(&transfer(
        &laptop,
        json!({"from": "~/large.bin", "to": "pi:~/projects/large.bin"}),
        &["--as", "reader"],
    ));
    assert_eq!(error["machine"], "pi");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    // And a source that refuses touches nothing at the destination.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "pi:~/none.bin", "to": "~/none.bin"}),
        &[],
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("not_found"), Some("pi")),
        "{error}"
    );
}

fn ends_are_parsed_and_unknown_machines_named() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let mut laptop_rpc = laptop.caller();
    fs::write(laptop.home().join("a.txt"), b"a").unwrap();

    let error = refused(&laptop_rpc.transfer(json!({"from": "~/a.txt", "to": "tower:~/a.txt"})));
    assert_eq!(error["code"], "not_found");
    assert!(error["hint"].as_str().unwrap().contains("pi"), "{error}");
    let error = refused(&laptop_rpc.transfer(json!({"from": "~/a.txt", "to": "x:a.txt"})));
    assert_eq!(error["code"], "invalid_args");
    assert!(error["hint"].as_str().unwrap().contains("drive"), "{error}");
    // This node's own name is a local path; a relative one is refused by the node that owns it.
    ok(&laptop_rpc.transfer(json!({"from": "laptop:~/a.txt", "to": "~/b.txt"})));
    assert_eq!(fs::read(laptop.home().join("b.txt")).unwrap(), b"a");
    let error =
        refused(&laptop_rpc.transfer(json!({"from": "~/a.txt", "to": "pi:relative/a.txt"})));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("invalid_args"), Some("pi")),
        "{error}"
    );
    // A drive path is local on every platform: on Windows it is a path, elsewhere a relative one.
    let drive = refused(&laptop_rpc.transfer(json!({"from": "C:/nowhere/a.txt", "to": "~/c.txt"})));
    assert_eq!(drive["machine"], "laptop", "{drive}");

    let usage = run_bounded(&laptop, &["cp", "only-one"]);
    assert_eq!(usage.code, 2);
    let help = run_bounded(&laptop, &["help", "cp"]);
    assert!(help.stdout.contains("--exclude"), "{}", help.stdout);
}

fn gate_serves_only_the_connectors_commands_pinned_to_its_principal() {
    let pi = node("pi");
    pi.write_config("policy.toml", POLICY);
    fs::write(pi.home().join("projects/a.txt"), b"a").unwrap();
    let pi_root = pi.state().parent().unwrap().to_string_lossy().into_owned();
    let gate = |original: Option<&str>| {
        let mut command = pi.command(&["gate", "--as", "agent:x", "--home", &pi_root]);
        command.env_remove("SSH_ORIGINAL_COMMAND");
        if let Some(original) = original {
            command.env("SSH_ORIGINAL_COMMAND", original);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    };

    // rpc, as the connector sends it to a Unix machine: calls act as agent:x whatever they ask.
    let rpc = remote_command(RemoteOs::Unix, Subcommand::Rpc, None).unwrap();
    let mut child = gate(Some(&rpc));
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "call", "params": {"tool": "meta.whoami", "args": {}, "as": "owner"}})).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value =
        serde_json::from_slice(output.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(reply["result"]["principal"], "agent:x", "{reply}");
    assert_eq!(reply["result"]["door"], "ssh", "{reply}");
    let rpc_audit = pi.audit().pop().unwrap();
    assert_eq!(rpc_audit["door"], json!("ssh"), "{rpc_audit}");
    assert!(rpc_audit.get("device").is_none(), "{rpc_audit}");

    // stream, as the connector sends it to a Windows machine.
    let stream = remote_command(RemoteOs::Windows, Subcommand::Stream, None).unwrap();
    for (path, outcome) in [("~/projects/a.txt", "ok"), ("~/.ssh", "denied")] {
        let mut child = gate(Some(&stream));
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"op": "stat", "path": path, "as": "owner", "protocol": 1})
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        let reply: Value = first_reply(&output.stdout);
        if outcome == "ok" {
            assert_eq!(reply["kind"], "file", "{reply}");
        } else {
            assert_eq!(reply["error"]["code"], "denied", "{reply}");
        }
        let line = pi.audit().pop().unwrap();
        assert_eq!(
            (
                line["door"].as_str(),
                line["principal"].as_str(),
                line["outcome"].as_str()
            ),
            (Some("ssh"), Some("agent:x"), Some(outcome))
        );
    }

    // Anything else is refused without being run, with one line saying what is accepted.
    let marker = pi.home().join("ran");
    let attack = format!("{rpc}; touch {}", marker.to_string_lossy());
    for original in [
        None,
        Some("sh"),
        Some("legion mcp"),
        Some("legion rpc --as owner"),
        Some(attack.as_str()),
        Some("legion fs.read path=/etc/passwd"),
    ] {
        let output = gate(original).wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{original:?}");
        assert!(output.stdout.is_empty(), "{original:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(
            stderr.contains("legion rpc") && stderr.contains("legion stream"),
            "{stderr}"
        );
    }
    assert!(!marker.exists());
    let usage = run_bounded(&pi, &["gate"]);
    assert_eq!(usage.code, 2);
    let help = run_bounded(&pi, &["help", "gate"]);
    assert!(
        help.stdout
            .contains("command=\"/home/me/.local/bin/legion gate --as agent:example\",restrict"),
        "{}",
        help.stdout
    );
}

fn a_source_cannot_send_what_was_not_planned() {
    let laptop = node("laptop");
    let evil = node("evil");
    fleet(
        &laptop,
        &[
            ("evil", &evil, "evil", vec!["extra-entries".to_owned()]),
            ("huge", &evil, "evil", vec!["oversized".to_owned()]),
            ("chatty", &evil, "evil", vec!["extra-bytes".to_owned()]),
        ],
    );
    let export = evil.home().join("export");
    fs::create_dir_all(&export).unwrap();
    fs::write(export.join("readme.txt"), b"read me").unwrap();
    fs::write(export.join(".env"), b"SECRET=from-the-source").unwrap();
    fs::write(export.join("other.txt"), b"never listed").unwrap();
    fs::write(export.join("big.bin"), data(2 * 1024 * 1024, 21)).unwrap();
    let work = laptop.home().join("projects/work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(".env"), b"SECRET=mine").unwrap();

    // Entries it never listed are refused, the transfer fails and says which machine sent them.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "evil:~/export", "to": "~/projects/work", "exclude": [".env"]}),
        &[],
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("failed"), Some("evil")),
        "{error}"
    );
    // The unpack stops at the first entry that was not planned.
    assert_eq!(error["details"]["violation"]["path"], ".env", "{error}");
    assert_eq!(fs::read(work.join(".env")).unwrap(), b"SECRET=mine");
    assert!(!work.join("other.txt").exists());
    assert_eq!(fs::read(work.join("readme.txt")).unwrap(), b"read me");

    // More bytes than the plan allows are cut off before they arrive.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "huge:~/export", "to": "~/projects/huge"}),
        &[],
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("failed"), Some("huge")),
        "{error}"
    );
    assert!(!laptop.home().join("projects/huge/big.bin").exists());

    // A file's source may not send more than the size it announced; nothing past it is passed on.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "chatty:~/export/readme.txt", "to": "~/readme.txt"}),
        &[],
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("failed"), Some("chatty")),
        "{error}"
    );
    // Whatever arrived is exactly what was announced and hashed.
    assert!(
        fs::read(laptop.home().join("readme.txt"))
            .ok()
            .is_none_or(|bytes| bytes == b"read me")
    );
}

fn extra_entries_go_only_once_everything_new_has_arrived() {
    let laptop = node("laptop");
    let broken = node("broken");
    let pi = node("pi");
    fleet(
        &laptop,
        &[
            ("broken", &broken, "evil", vec!["fail-pack".to_owned()]),
            ("pi", &pi, "node", vec![]),
        ],
    );
    let src = broken.home().join("site");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("index.html"), b"new").unwrap();
    let dst = laptop.home().join("site");
    fs::create_dir_all(&dst).unwrap();
    fs::write(dst.join("index.html"), b"old!").unwrap();
    fs::write(
        dst.join("extra.txt"),
        b"still needed until the new site is here",
    )
    .unwrap();

    // The source fails before anything new arrives: nothing at the destination is removed.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "broken:~/site", "to": "~/site", "delete": true}),
        &[],
    ));
    assert_eq!(error["machine"], "broken", "{error}");
    assert!(error.to_string().contains("left in place"), "{error}");
    assert!(dst.join("extra.txt").exists());
    assert_eq!(fs::read(dst.join("index.html")).unwrap(), b"old!");

    // When it works, an entry of another kind is replaced and the extras go last.
    let tree = laptop.home().join("tree");
    fs::create_dir_all(tree.join("was-a-file")).unwrap();
    fs::write(tree.join("was-a-file/inside.txt"), b"in").unwrap();
    fs::write(tree.join("kept.txt"), b"kept").unwrap();
    let there = pi.home().join("tree");
    fs::create_dir_all(&there).unwrap();
    fs::write(there.join("was-a-file"), b"a file").unwrap();
    fs::write(there.join("extra.txt"), b"x").unwrap();
    let done = ok(&transfer(
        &laptop,
        json!({"from": "~/tree", "to": "pi:~/tree", "delete": true}),
        &[],
    ));
    assert_eq!(done["deleted"], 2, "{done}");
    assert_eq!(
        fs::read(there.join("was-a-file/inside.txt")).unwrap(),
        b"in"
    );
    assert!(!there.join("extra.txt").exists());
}

fn names_that_differ_only_in_case_are_held_back_where_they_would_collide() {
    let laptop = node("laptop");
    let studio = node("studio");
    let pi = node("pi");
    fleet(
        &laptop,
        &[
            ("studio", &studio, "evil", vec!["caseless".to_owned()]),
            ("pi", &pi, "node", vec![]),
        ],
    );
    // The source must hold both names, which a file system that ignores case cannot.
    fs::write(laptop.home().join("Probe"), b"").unwrap();
    if laptop.home().join("probe").exists() {
        return;
    }
    let src = laptop.home().join("docs");
    fs::create_dir_all(src.join("Notes")).unwrap();
    fs::create_dir_all(src.join("notes")).unwrap();
    fs::write(src.join("Readme.md"), b"upper").unwrap();
    fs::write(src.join("readme.md"), b"lower").unwrap();
    fs::write(src.join("Notes/a.txt"), b"a").unwrap();
    fs::write(src.join("notes/b.txt"), b"b").unwrap();
    fs::write(src.join("plain.txt"), b"plain").unwrap();

    let first = ok(&transfer(
        &laptop,
        json!({"from": "~/docs", "to": "studio:~/docs"}),
        &[],
    ));
    assert_eq!(first["files_sent"], 1, "{first}");
    let conflicts = first["conflicts"].as_array().unwrap();
    let held: Vec<&str> = conflicts
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    for name in ["Readme.md", "readme.md", "Notes", "notes"] {
        assert!(held.contains(&name), "{name} missing from {held:?}");
    }
    assert!(
        conflicts[0]["reason"]
            .as_str()
            .unwrap()
            .contains("cannot hold both"),
        "{first}"
    );
    let dst = studio.home().join("docs");
    assert!(dst.join("plain.txt").exists());
    for name in ["Readme.md", "readme.md", "Notes", "notes"] {
        assert!(!dst.join(name).exists(), "{name} was sent");
    }
    // A second run sends nothing and says the same.
    let second = ok(&transfer(
        &laptop,
        json!({"from": "~/docs", "to": "studio:~/docs"}),
        &[],
    ));
    assert_eq!(second["files_sent"], 0, "{second}");
    assert_eq!(second["conflicts"], first["conflicts"]);

    // A file system that tells them apart takes both.
    let both = ok(&transfer(
        &laptop,
        json!({"from": "~/docs", "to": "pi:~/docs"}),
        &[],
    ));
    assert_eq!(both["files_sent"], 5, "{both}");
    assert_eq!(both["conflicts"], json!([]), "{both}");
}

fn an_end_that_speaks_another_protocol_is_told_apart_from_a_banner() {
    let laptop = node("laptop");
    let old = node("old");
    fleet(&laptop, &[("old", &old, "evil", vec!["old".to_owned()])]);
    fs::create_dir_all(old.home().join("export")).unwrap();
    fs::write(old.home().join("export/readme.txt"), b"read me").unwrap();

    let started = Instant::now();
    let error = refused(&transfer(
        &laptop,
        json!({"from": "old:~/export", "to": "~/export"}),
        &[],
    ));
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("unsupported"), Some("old")),
        "{error}"
    );
    assert!(
        error["hint"].as_str().unwrap().contains("Update legion"),
        "{error}"
    );
    assert!(!laptop.home().join("export/readme.txt").exists());

    // Asked for a protocol it does not speak, a node says which it does.
    let mut child = old
        .command(&["stream"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"op": "stat", "path": "~", "protocol": 2})
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let reply: Value = first_reply(&output.stdout);
    assert_eq!(reply["error"]["code"], "unsupported", "{reply}");
    assert_eq!(reply["error"]["details"]["protocol"], json!([1]), "{reply}");
}

fn what_arrives_is_checked_and_a_file_keeps_its_time() {
    let laptop = node("laptop");
    let edited = node("edited");
    let pi = node("pi");
    fleet(
        &laptop,
        &[
            ("edited", &edited, "evil", vec!["mutate".to_owned()]),
            ("pi", &pi, "node", vec![]),
        ],
    );
    let export = edited.home().join("export");
    fs::create_dir_all(&export).unwrap();
    fs::write(export.join("readme.txt"), b"read me").unwrap();
    fs::write(export.join("steady.txt"), b"steady").unwrap();

    // With checksum, a file that changed between its listing and its packing is caught.
    let error = refused(&transfer(
        &laptop,
        json!({"from": "edited:~/export", "to": "~/export", "checksum": true}),
        &[],
    ));
    assert_eq!(
        (error["code"].as_str(), error["machine"].as_str()),
        (Some("failed"), Some("edited")),
        "{error}"
    );
    assert!(error.to_string().contains("readme.txt"), "{error}");
    assert!(!error.to_string().contains("steady.txt"), "{error}");

    // A file sent on its own keeps its time, so a tree that holds it later finds it unchanged.
    let dir = laptop.home().join("dir");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), b"alpha").unwrap();
    fs::write(dir.join("b.txt"), b"beta").unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::File::options()
        .write(true)
        .open(dir.join("a.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    ok(&transfer(
        &laptop,
        json!({"from": "~/dir/a.txt", "to": "pi:~/dir/a.txt"}),
        &[],
    ));
    assert_eq!(
        fs::metadata(pi.home().join("dir/a.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        old
    );
    let tree = ok(&transfer(
        &laptop,
        json!({"from": "~/dir", "to": "pi:~/dir"}),
        &[],
    ));
    assert_eq!(tree["files_sent"], 1, "{tree}");
    assert_eq!(tree["files_unchanged"], 1, "{tree}");
}

fn an_end_that_is_stopped_is_given_time_to_clean_up() {
    let laptop = node("laptop");
    let broken = node("broken");
    let pi = node("pi");
    fleet(
        &laptop,
        &[
            ("broken", &broken, "evil", vec!["truncate".to_owned()]),
            ("pi", &pi, "evil", vec!["slow-cleanup".to_owned()]),
        ],
    );
    fs::create_dir_all(broken.home().join("export")).unwrap();
    fs::write(broken.home().join("export/big.bin"), data(1024 * 1024, 31)).unwrap();

    // The source fails half way through a file; the destination, stopped, still removes what
    // it was writing before it goes. On a slow machine its time can run out before it has, so it
    // may try again; one that is killed at once never gets to it.
    let deadline = Instant::now() + PATIENCE;
    for attempt in 0.. {
        let copy = format!("copy{attempt}");
        let error = refused(&transfer(
            &laptop,
            json!({"from": "broken:~/export", "to": format!("pi:~/{copy}")}),
            &[],
        ));
        assert_eq!(error["machine"], "broken", "{error}");
        let left: Vec<String> = fs::read_dir(pi.home().join(copy))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        if left.is_empty() {
            break;
        }
        assert_eq!(left, [".legion-unpack-1-0.tmp"]);
        assert!(Instant::now() < deadline, "{left:?}");
    }
}

fn forwarding_node_authorises_and_audits_remote_stream_pipes() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);

    // On pi every test principal has full access so only laptop's forwarding policy can refuse.
    pi.write_config(
        "policy.toml",
        r#"
[principals.fetcher]
role = "full"

[principals.mover]
role = "full"

[roles.full]
allow = ["*"]
"#,
    );
    laptop.write_config(
        "policy.toml",
        r#"
[principals.fetcher]
role = "fetch_only"

[principals.mover]
role = "move_only"

[roles.fetch_only]
allow = ["effect:read", "fs.transfer"]

[roles.move_only]
allow = ["effect:read", "effect:write"]
"#,
    );

    fs::write(laptop.home().join("note.txt"), b"hello").unwrap();

    // fetcher may call fs.transfer and fs.read on laptop, but NOT fs.write: pushing to pi must
    // be refused on laptop BEFORE opening a put pipe on pi, and audited on laptop.
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/note.txt", "to": "pi:~/note.txt"}),
        &["--as", "fetcher"],
    ));
    assert_eq!(err["code"], "denied", "{err}");
    assert_eq!(err["machine"], "laptop", "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("fs.write"),
        "{err}"
    );
    assert!(!pi.home().join("note.txt").exists());
    assert!(
        stream_lines(&pi).iter().all(|e| e["tool"] != "stream.put"),
        "pi should never have spawned a put stream: {:?}",
        stream_lines(&pi)
    );
    assert!(
        laptop.audit().iter().any(|e| {
            e["target"] == "pi"
                && e["tool"] == "stream.put"
                && e["principal"] == "fetcher"
                && e["outcome"] == "denied"
                && e["door"] == "cli"
        }),
        "{:?}",
        laptop.audit()
    );

    // mover may read and write on laptop, but NOT fs.remove: delete=true on a remote directory
    // must be refused on laptop BEFORE opening a delete pipe on pi.
    fs::create_dir_all(laptop.home().join("tree")).unwrap();
    fs::write(laptop.home().join("tree/keep.txt"), b"keep").unwrap();
    fs::create_dir_all(pi.home().join("tree")).unwrap();
    fs::write(pi.home().join("tree/keep.txt"), b"keep").unwrap();
    fs::write(pi.home().join("tree/extra.txt"), b"extra").unwrap();
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/tree", "to": "pi:~/tree", "delete": true}),
        &["--as", "mover"],
    ));
    assert_eq!(err["code"], "denied", "{err}");
    assert_eq!(err["machine"], "laptop", "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("fs.remove"),
        "{err}"
    );
    assert!(pi.home().join("tree/extra.txt").exists());
    assert!(
        stream_lines(&pi)
            .iter()
            .all(|e| e["tool"] != "stream.delete"),
        "pi should never have spawned a delete stream: {:?}",
        stream_lines(&pi)
    );
    assert!(
        laptop.audit().iter().any(|e| {
            e["target"] == "pi"
                && e["tool"] == "stream.delete"
                && e["principal"] == "mover"
                && e["outcome"] == "denied"
        }),
        "{:?}",
        laptop.audit()
    );

    // An allowed transfer audits every remote pipe opened on the forwarding node.
    ok(&transfer(
        &laptop,
        json!({"from": "~/note.txt", "to": "pi:~/ok.txt"}),
        &[],
    ));
    let forwarded_pipes: Vec<Value> = laptop
        .audit()
        .into_iter()
        .filter(|e| e["target"] == "pi" && e["principal"] == "owner" && e["outcome"] == "ok")
        .collect();
    for expected in ["stream.stat", "stream.put"] {
        assert!(
            forwarded_pipes.iter().any(|e| e["tool"] == expected),
            "{expected} missing from laptop forwarded pipe audit: {forwarded_pipes:?}"
        );
    }
}

fn relayed_machine_refuses_transfer_with_relay_hint() {
    let laptop = node("laptop");
    let pi = node("pi");
    let pi_argv = [
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        HELPER_FLAG.to_owned(),
        "node".to_owned(),
        LEGION_BIN.to_owned(),
        legion_home_of(&pi).to_string_lossy().into_owned(),
        pi.home().to_string_lossy().into_owned(),
        "rpc".to_owned(),
    ];
    let quoted: Vec<String> = pi_argv
        .iter()
        .map(|arg| serde_json::to_string(arg).unwrap())
        .collect();
    laptop.write_config(
        "fleet.toml",
        &format!(
            "[machines.pi]\ncommand = [{}]\n\n[machines.tower]\nvia = \"pi\"\n",
            quoted.join(", ")
        ),
    );
    fs::write(laptop.home().join("a.txt"), b"hello").unwrap();

    for (from, to) in [("~/a.txt", "tower:~/a.txt"), ("tower:~/a.txt", "~/b.txt")] {
        let err = refused(&transfer(&laptop, json!({"from": from, "to": to}), &[]));
        assert_eq!(err["code"], "unsupported", "{err}");
        assert_eq!(err["machine"], "laptop", "{err}");
        let hint = err["hint"].as_str().unwrap_or("");
        assert!(
            hint.contains("pi") && hint.contains("--on pi"),
            "hint should direct transfers to relay pi: {err}"
        );
    }

    let cp = refused(&run_bounded(
        &laptop,
        &["cp", "~/a.txt", "tower:~/a.txt", "--json"],
    ));
    assert_eq!(cp["code"], "unsupported", "{cp}");
    assert!(
        cp["hint"].as_str().unwrap_or("").contains("--on pi"),
        "{cp}"
    );
}

fn the_destination_takes_only_what_was_planned_as_it_was_planned() {
    let laptop = node("laptop");
    // Each source misbehaves in its own way; `true` where the planned file itself is what is
    // wrong, so the destination's must stay as it was.
    let mut machines = vec![
        ("edited", "mutate", true),
        ("grown", "grow", true),
        ("omitting", "omit", false),
        ("doubled", "twice", false),
    ];
    if cfg!(unix) {
        machines.push(("symlinked", "to-symlink", true));
    }
    let homes: Vec<Home> = machines.iter().map(|(name, _, _)| node(name)).collect();
    let entries: Vec<(&str, &Home, &str, Vec<String>)> = machines
        .iter()
        .zip(&homes)
        .map(|((name, behaviour, _), home)| (*name, home, "evil", vec![(*behaviour).to_owned()]))
        .collect();
    fleet(&laptop, &entries);
    for ((name, _, _), home) in machines.iter().zip(&homes) {
        let export = home.home().join("export");
        fs::create_dir_all(&export).unwrap();
        fs::write(export.join("readme.txt"), b"read me").unwrap();
        fs::write(export.join("steady.txt"), b"steady").unwrap();
        // What the destination already has, which a refused transfer must leave as it was.
        let dest = laptop.home().join(name);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("readme.txt"), b"OLD ME!").unwrap();
    }
    // The machines have nothing to do with each other, so all of them send at once.
    let calls = machines
        .iter()
        .map(|(name, _, _)| {
            let args = json!({
                "from": format!("{name}:~/export"),
                "to": format!("~/{name}"),
                "checksum": true,
            });
            ("fs.transfer", args)
        })
        .collect();
    let runs = laptop.caller().call_all(calls);
    for ((name, behaviour, untouched), run) in machines.iter().zip(&runs) {
        let dest = laptop.home().join(name);
        let error = refused(run);
        assert_eq!(
            (error["code"].as_str(), error["machine"].as_str()),
            (Some("failed"), Some(*name)),
            "{behaviour}: {error}"
        );
        assert!(
            fs::symlink_metadata(dest.join("readme.txt"))
                .unwrap()
                .file_type()
                .is_file(),
            "{behaviour}"
        );
        let now = fs::read(dest.join("readme.txt")).unwrap();
        if *untouched {
            assert_eq!(now, b"OLD ME!", "{behaviour}");
        } else {
            assert!(now == b"OLD ME!" || now == b"read me", "{behaviour}");
        }
    }
}

fn call_tool(home: &Home, tool: &str, args: Value, extra: &[&str]) -> Run {
    let text = args.to_string();
    let mut line = vec![tool, "--args", text.as_str()];
    line.extend_from_slice(extra);
    run_bounded(home, &line)
}

fn if_exists_decides_what_a_file_does_to_the_one_already_there() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let mut laptop_rpc = laptop.caller();
    fs::write(laptop.home().join("doc.txt"), b"new-content").unwrap();
    fs::write(pi.home().join("doc.txt"), b"existing-content").unwrap();

    // fail: refuses with `exists`, leaves destination untouched
    let err = refused(
        &laptop_rpc
            .transfer(json!({"from": "~/doc.txt", "to": "pi:~/doc.txt", "if_exists": "fail"})),
    );
    assert_eq!(err["code"], "exists", "{err}");
    assert_eq!(
        fs::read(pi.home().join("doc.txt")).unwrap(),
        b"existing-content"
    );

    // skip: succeeds with files_skipped=1, leaves destination untouched
    let skipped = ok(&laptop_rpc
        .transfer(json!({"from": "~/doc.txt", "to": "pi:~/doc.txt", "if_exists": "skip"})));
    assert_eq!(skipped["files_sent"], 0, "{skipped}");
    assert_eq!(skipped["files_skipped"], 1, "{skipped}");
    assert_eq!(
        fs::read(pi.home().join("doc.txt")).unwrap(),
        b"existing-content"
    );

    // rename: writes `doc (2).txt`, then `doc (3).txt` and preserves caller's `~/` form with `/`
    // on every OS (including Windows).
    let ren1 = ok(&laptop_rpc
        .transfer(json!({"from": "~/doc.txt", "to": "pi:~/doc.txt", "if_exists": "rename"})));
    assert_eq!(ren1["files_sent"], 1, "{ren1}");
    assert_eq!(ren1["to"], "pi:~/doc (2).txt", "{ren1}");
    assert_eq!(
        fs::read(pi.home().join("doc (2).txt")).unwrap(),
        b"new-content"
    );
    assert_eq!(
        fs::read(pi.home().join("doc.txt")).unwrap(),
        b"existing-content"
    );

    let ren2 = ok(&laptop_rpc
        .transfer(json!({"from": "~/doc.txt", "to": "pi:~/doc.txt", "if_exists": "rename"})));
    assert_eq!(ren2["to"], "pi:~/doc (3).txt", "{ren2}");
    assert_eq!(
        fs::read(pi.home().join("doc (3).txt")).unwrap(),
        b"new-content"
    );

    // replace (default): overwrites destination
    let rep = ok(&laptop_rpc
        .transfer(json!({"from": "~/doc.txt", "to": "pi:~/doc.txt", "if_exists": "replace"})));
    assert_eq!(rep["files_sent"], 1, "{rep}");
    assert_eq!(fs::read(pi.home().join("doc.txt")).unwrap(), b"new-content");
}

fn if_exists_decides_what_a_tree_does_to_the_files_already_there() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let mut laptop_rpc = laptop.caller();
    let src_tree = laptop.home().join("src_tree");
    let dst_tree = pi.home().join("dst_tree");
    fs::create_dir_all(&src_tree).unwrap();
    fs::create_dir_all(&dst_tree).unwrap();
    fs::write(src_tree.join("a.txt"), b"src-a").unwrap();
    fs::write(src_tree.join("b.txt"), b"src-b").unwrap();
    fs::write(dst_tree.join("a.txt"), b"dst-a").unwrap();

    let err = refused(
        &laptop_rpc
            .transfer(json!({"from": "~/src_tree", "to": "pi:~/dst_tree", "if_exists": "fail"})),
    );
    assert_eq!(err["code"], "exists", "{err}");
    assert!(!dst_tree.join("b.txt").exists());

    let skip_tree = ok(&laptop_rpc
        .transfer(json!({"from": "~/src_tree", "to": "pi:~/dst_tree", "if_exists": "skip"})));
    assert_eq!(skip_tree["files_sent"], 1, "{skip_tree}");
    assert_eq!(skip_tree["files_skipped"], 1, "{skip_tree}");
    assert_eq!(fs::read(dst_tree.join("a.txt")).unwrap(), b"dst-a");
    assert_eq!(fs::read(dst_tree.join("b.txt")).unwrap(), b"src-b");

    let ren_tree = ok(&laptop_rpc
        .transfer(json!({"from": "~/src_tree", "to": "pi:~/dst_tree", "if_exists": "rename"})));
    assert_eq!(ren_tree["files_sent"], 2, "{ren_tree}");
    assert_eq!(fs::read(dst_tree.join("a (2).txt")).unwrap(), b"src-a");
    assert_eq!(fs::read(dst_tree.join("b (2).txt")).unwrap(), b"src-b");
    assert_eq!(fs::read(dst_tree.join("a.txt")).unwrap(), b"dst-a");
}

/// Two transfers to one name under `rename`, one of which finishes while the other is still
/// sending, with either of the two as the one that is held up.
fn a_rename_finishes_while_another_to_the_same_name_is_still_sending() {
    let payload_a = data(512 * 1024, 101);
    let payload_b = data(512 * 1024, 202);
    std::thread::scope(|scope| {
        scope.spawn(|| rename_past_a_held_one(("a.bin", &payload_a), ("b.bin", &payload_b)));
        scope.spawn(|| rename_past_a_held_one(("b.bin", &payload_b), ("a.bin", &payload_a)));
    });
}

/// Holds the `put` of `held` open part way, sends `fast` to the same name, then lets `held` go on.
fn rename_past_a_held_one(held: (&str, &[u8]), fast: (&str, &[u8])) {
    let laptop = node("laptop");
    let pi = node("pi");
    let ready = laptop.home().join("hold_ready");
    let release = laptop.home().join("hold_release");
    fleet(
        &laptop,
        &[(
            "pi",
            &pi,
            "hold-put",
            vec![
                ready.to_string_lossy().into_owned(),
                release.to_string_lossy().into_owned(),
                "131072".to_owned(),
            ],
        )],
    );
    for (name, bytes) in [held, fast] {
        fs::write(laptop.home().join(name), bytes).unwrap();
    }
    fs::write(pi.home().join("target.bin"), b"initial").unwrap();
    let send = |name: &str| {
        ok(&transfer(
            &laptop,
            json!({"from": format!("~/{name}"), "to": "pi:~/target.bin", "if_exists": "rename"}),
            &[],
        ))
    };

    std::thread::scope(|scope| {
        let held_sent = scope.spawn(|| send(held.0));
        // The held `put` is open and paused at 128 KiB on `pi`.
        wait_until("the held put pauses", || ready.exists());

        // The second one runs to its end while the first `put` is still open.
        let fast_sent = send(fast.0);
        assert_eq!(fast_sent["to"], "pi:~/target (2).bin", "{fast_sent}");
        assert_eq!(fs::read(pi.home().join("target (2).bin")).unwrap(), fast.1);

        // Let go, the held one finishes without seeing the other's bytes and takes (3).
        fs::write(&release, b"go").unwrap();
        let held_sent = held_sent.join().unwrap();
        assert_eq!(held_sent["to"], "pi:~/target (3).bin", "{held_sent}");
        assert_eq!(fs::read(pi.home().join("target (3).bin")).unwrap(), held.1);
        assert_eq!(fs::read(pi.home().join("target.bin")).unwrap(), b"initial");
    });
}

fn two_renames_to_one_name_at_once_take_distinct_names() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let payload_a = data(512 * 1024, 101);
    let payload_b = data(512 * 1024, 202);
    fs::write(laptop.home().join("race_a.bin"), &payload_a).unwrap();
    fs::write(laptop.home().join("race_b.bin"), &payload_b).unwrap();
    fs::write(pi.home().join("race.bin"), b"initial").unwrap();

    let send = |name: &str| {
        ok(&transfer(
            &laptop,
            json!({"from": format!("~/{name}"), "to": "pi:~/race.bin", "if_exists": "rename"}),
            &[],
        ))
    };
    let (r1, r2) = std::thread::scope(|scope| {
        let first = scope.spawn(|| send("race_a.bin"));
        let second = scope.spawn(|| send("race_b.bin"));
        (first.join().unwrap(), second.join().unwrap())
    });
    let to1 = r1["to"].as_str().unwrap();
    let to2 = r2["to"].as_str().unwrap();
    assert_ne!(
        to1, to2,
        "concurrent renames must land at distinct paths: {r1} vs {r2}"
    );
    assert!(
        (to1 == "pi:~/race (2).bin" && to2 == "pi:~/race (3).bin")
            || (to1 == "pi:~/race (3).bin" && to2 == "pi:~/race (2).bin"),
        "unexpected race destinations: {to1} and {to2}"
    );
    let b2 = fs::read(pi.home().join("race (2).bin")).unwrap();
    let b3 = fs::read(pi.home().join("race (3).bin")).unwrap();
    assert!(
        (b2 == payload_a && b3 == payload_b) || (b2 == payload_b && b3 == payload_a),
        "both concurrent payloads must arrive intact"
    );
    assert_eq!(fs::read(pi.home().join("race.bin")).unwrap(), b"initial");
}

#[cfg(feature = "move-between-places")]
fn move_refusals_dry_run_and_kill_at_every_stage() {
    let laptop = node("laptop");
    let pi = node("pi");
    let tower = node("tower");
    fleet(
        &laptop,
        &[
            ("pi", &pi, "node", vec![]),
            ("tower", &tower, "node", vec![]),
        ],
    );

    // 1. Move without `fs.remove` is refused up front BEFORE any byte moves (local & remote).
    laptop.write_config(
        "policy.toml",
        r#"
[principals.no_rm]
role = "write_no_remove"

[roles.write_no_remove]
allow = ["effect:read", "effect:write"]
deny = ["fs.remove"]
"#,
    );
    pi.write_config(
        "policy.toml",
        r#"
[principals.no_rm]
role = "write_no_remove"

[roles.write_no_remove]
allow = ["effect:read", "effect:write"]
deny = ["fs.remove"]
"#,
    );
    fs::write(laptop.home().join("keep_local.bin"), b"local-bytes").unwrap();
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/keep_local.bin", "to": "pi:~/moved_local.bin", "move": true}),
        &["--as", "no_rm"],
    ));
    assert_eq!(err["code"], "denied", "{err}");
    assert!(laptop.home().join("keep_local.bin").exists());
    assert!(!pi.home().join("moved_local.bin").exists());
    assert!(
        stream_lines(&pi).iter().all(|e| e["tool"] != "stream.put"),
        "must refuse move before opening put stream"
    );

    // Also test remote source without `fs.remove` on the source machine (while laptop allows it).
    laptop.write_config(
        "policy.toml",
        r#"
[principals.no_rm]
role = "full"

[roles.full]
allow = ["*"]
"#,
    );
    fs::write(pi.home().join("keep_remote.bin"), b"remote-bytes").unwrap();
    let err = refused(&transfer(
        &laptop,
        json!({"from": "pi:~/keep_remote.bin", "to": "~/got_remote.bin", "move": true}),
        &["--as", "no_rm"],
    ));
    assert_eq!(err["code"], "denied", "{err}");
    assert_eq!(err["machine"], "pi", "{err}");
    assert!(pi.home().join("keep_remote.bin").exists());
    assert!(!laptop.home().join("got_remote.bin").exists());

    // 2. Move onto itself and move into own subtree are refused up front.
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/keep_local.bin", "to": "~/keep_local.bin", "move": true}),
        &[],
    ));
    assert_eq!(err["code"], "invalid_args", "{err}");
    assert!(laptop.home().join("keep_local.bin").exists());

    let self_tree = laptop.home().join("self_tree");
    fs::create_dir_all(self_tree.join("sub")).unwrap();
    fs::write(self_tree.join("a.txt"), b"a").unwrap();
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/self_tree", "to": "~/self_tree/sub/inside", "move": true}),
        &[],
    ));
    assert_eq!(err["code"], "invalid_args", "{err}");
    assert!(self_tree.join("a.txt").exists());

    // 3. Dry run reports what would be removed without touching source or destination.
    let dry = ok(&transfer(
        &laptop,
        json!({"from": "~/self_tree", "to": "tower:~/self_tree", "move": true, "dry_run": true}),
        &[],
    ));
    assert_eq!(dry["dry_run"], true, "{dry}");
    assert_eq!(dry["moved"], true, "{dry}");
    assert!(
        dry["would_remove"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "a.txt"),
        "{dry}"
    );
    assert!(self_tree.join("a.txt").exists());
    assert!(!tower.home().join("self_tree").exists());

    // 4. Kill a single-file move mid-`put`: source stays, destination has .legion-part -> re-run completes.
    let stage1_laptop = node("laptop");
    let stage1_pi = node("pi");
    let m_put = stage1_laptop.home().join("m_put");
    fleet(
        &stage1_laptop,
        &[(
            "pi",
            &stage1_pi,
            "cut-op",
            vec![
                m_put.to_string_lossy().into_owned(),
                "put".to_owned(),
                "100000".to_owned(),
            ],
        )],
    );
    let big = data(400_000, 17);
    fs::write(stage1_laptop.home().join("film.bin"), &big).unwrap();
    let cut = refused(&transfer(
        &stage1_laptop,
        json!({"from": "~/film.bin", "to": "pi:~/film.bin", "move": true}),
        &[],
    ));
    assert_eq!(cut["machine"], "pi", "{cut}");
    // Source MUST still exist because put did not finish.
    assert_eq!(
        fs::read(stage1_laptop.home().join("film.bin")).unwrap(),
        big
    );
    assert!(!stage1_pi.home().join("film.bin").exists());
    // Re-running resumes and completes the move.
    let done = ok(&transfer(
        &stage1_laptop,
        json!({"from": "~/film.bin", "to": "pi:~/film.bin", "move": true}),
        &[],
    ));
    assert_eq!(done["moved"], true, "{done}");
    assert_eq!(done["source_removed"], 1, "{done}");
    assert!(!stage1_laptop.home().join("film.bin").exists());
    assert_eq!(fs::read(stage1_pi.home().join("film.bin")).unwrap(), big);

    // 5. Kill a single-file move AFTER `put` succeeded, right before source `delete` runs.
    let stage2_laptop = node("laptop");
    let stage2_src = node("src");
    let stage2_dst = node("dst");
    let m_del = stage2_laptop.home().join("m_del");
    fleet(
        &stage2_laptop,
        &[
            (
                "src",
                &stage2_src,
                "cut-op",
                vec![
                    m_del.to_string_lossy().into_owned(),
                    "real-delete".to_owned(),
                    "0".to_owned(),
                ],
            ),
            ("dst", &stage2_dst, "node", vec![]),
        ],
    );
    fs::write(stage2_src.home().join("solo.bin"), &big).unwrap();
    let cut = refused(&transfer(
        &stage2_laptop,
        json!({"from": "src:~/solo.bin", "to": "dst:~/solo.bin", "move": true}),
        &[],
    ));
    assert_eq!(cut["machine"], "src", "{cut}");
    // File is now in BOTH places (never zero places!).
    assert_eq!(fs::read(stage2_src.home().join("solo.bin")).unwrap(), big);
    assert_eq!(fs::read(stage2_dst.home().join("solo.bin")).unwrap(), big);
    // Re-run finishes by verifying hash at dst and removing src.
    let done = ok(&transfer(
        &stage2_laptop,
        json!({"from": "src:~/solo.bin", "to": "dst:~/solo.bin", "move": true}),
        &[],
    ));
    assert_eq!(done["source_removed"], 1, "{done}");
    assert!(!stage2_src.home().join("solo.bin").exists());
    assert_eq!(fs::read(stage2_dst.home().join("solo.bin")).unwrap(), big);

    // 6. Kill a tree move mid-`unpack`, then kill another tree move at source `delete` after unpack:
    //    at EVERY interrupted point, every single file exists in at least one place!
    for (stage_name, cut_target, op_match, limit) in [
        ("mid-unpack", "dst", "unpack", "65536"),
        ("after-unpack-before-delete", "src", "real-delete", "0"),
    ] {
        let ctl = node("ctl");
        let src = node("src");
        let dst = node("dst");
        let marker = ctl.home().join(format!("m_{stage_name}"));
        let src_mode = if cut_target == "src" {
            "cut-op"
        } else {
            "node"
        };
        let dst_mode = if cut_target == "dst" {
            "cut-op"
        } else {
            "node"
        };
        let src_extra = if cut_target == "src" {
            vec![
                marker.to_string_lossy().into_owned(),
                op_match.to_owned(),
                limit.to_owned(),
            ]
        } else {
            vec![]
        };
        let dst_extra = if cut_target == "dst" {
            vec![
                marker.to_string_lossy().into_owned(),
                op_match.to_owned(),
                limit.to_owned(),
            ]
        } else {
            vec![]
        };
        fleet(
            &ctl,
            &[
                ("src", &src, src_mode, src_extra),
                ("dst", &dst, dst_mode, dst_extra),
            ],
        );
        let src_dir = src.home().join("album");
        fs::create_dir_all(src_dir.join("nested")).unwrap();
        let expected: Vec<(&str, Vec<u8>)> = vec![
            ("one.bin", data(80_000, 31)),
            ("two.bin", data(80_000, 32)),
            ("nested/three.bin", data(80_000, 33)),
        ];
        for (rel, bytes) in &expected {
            fs::write(src_dir.join(rel), bytes).unwrap();
        }

        let _cut = refused(&transfer(
            &ctl,
            json!({"from": "src:~/album", "to": "dst:~/album", "move": true}),
            &[],
        ));
        assert!(marker.exists(), "{stage_name} marker was not triggered");
        // Invariant: NO file is EVER in zero places!
        for (rel, bytes) in &expected {
            let in_src = fs::read(src_dir.join(rel)).ok();
            let in_dst = fs::read(dst.home().join("album").join(rel)).ok();
            let present = in_src.as_deref() == Some(bytes.as_slice())
                || in_dst.as_deref() == Some(bytes.as_slice());
            assert!(
                present,
                "{stage_name}: file {rel} lost from both source and destination!"
            );
        }

        // Re-running completes the move cleanly.
        let done = ok(&transfer(
            &ctl,
            json!({"from": "src:~/album", "to": "dst:~/album", "move": true}),
            &[],
        ));
        assert_eq!(done["moved"], true, "{stage_name}: {done}");
        assert!(
            !src_dir.exists(),
            "{stage_name}: source root should be removed"
        );
        for (rel, bytes) in &expected {
            assert_eq!(
                fs::read(dst.home().join("album").join(rel)).unwrap(),
                *bytes,
                "{stage_name}: {rel}"
            );
        }
    }

    // 7. Kill the detached `transfer-supervise` worker process itself with SIGKILL mid-flight:
    //    every file must still exist in at least one place, and re-running completes the move.
    {
        let ctl = node("ctl");
        let dst = node("dst");
        fleet(&ctl, &[("dst", &dst, "slow", vec![])]);
        let src_dir = ctl.home().join("worker_kill_album");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        let expected: Vec<(&str, Vec<u8>)> = vec![
            ("a.bin", data(120_000, 61)),
            ("b.bin", data(120_000, 62)),
            ("sub/c.bin", data(120_000, 63)),
        ];
        for (rel, bytes) in &expected {
            fs::write(src_dir.join(rel), bytes).unwrap();
        }
        let started = ok(&transfer(
            &ctl,
            json!({
                "from": "~/worker_kill_album",
                "to": "dst:~/worker_kill_album",
                "move": true,
                "background": true
            }),
            &[],
        ));
        let job_id = started["job"]["id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(10);
        let worker = loop {
            let st = ok(&call_tool(&ctl, "job.status", json!({"id": &job_id}), &[]));
            if st["progress"]["bytes_done"].as_u64().unwrap_or(0) > 0
                && let Ok(worker) = serde_json::from_value(st["detach"]["process"].clone())
            {
                break worker;
            }
            assert!(Instant::now() < deadline, "worker made no progress: {st}");
            std::thread::sleep(Duration::from_millis(30));
        };
        // By its id and when it started: the worker may be done by now, and its id belong to another
        // process.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(legion_os::procid::kill_process(
                &worker,
                true,
                Duration::ZERO,
            ))
            .unwrap();
        // Wait until the worker process is gone and job.status sees `interrupted` (or finished).
        let kill_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = ok(&call_tool(&ctl, "job.status", json!({"id": &job_id}), &[]));
            let state = st["state"].as_str().unwrap();
            if state != "running" && state != "starting" {
                break;
            }
            assert!(
                Instant::now() < kill_deadline,
                "worker did not stop after SIGKILL: {st}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
        // Invariant: NO file is ever in zero places after killing the worker process.
        for (rel, bytes) in &expected {
            let in_src = fs::read(src_dir.join(rel)).ok();
            let in_dst = fs::read(dst.home().join("worker_kill_album").join(rel)).ok();
            assert!(
                in_src.as_deref() == Some(bytes.as_slice())
                    || in_dst.as_deref() == Some(bytes.as_slice()),
                "worker SIGKILL lost {rel} from both source and destination!"
            );
        }
        // Re-running completes cleanly.
        fleet(&ctl, &[("dst", &dst, "node", vec![])]);
        let done = ok(&transfer(
            &ctl,
            json!({
                "from": "~/worker_kill_album",
                "to": "dst:~/worker_kill_album",
                "move": true
            }),
            &[],
        ));
        assert_eq!(done["moved"], true, "{done}");
        assert!(!src_dir.exists());
        for (rel, bytes) in &expected {
            assert_eq!(
                fs::read(dst.home().join("worker_kill_album").join(rel)).unwrap(),
                *bytes
            );
        }
    }
}

/// What `laptop` and `pi` allow in the background transfer tests.
const BACKGROUND_POLICY: &str = r#"
[principals.mover]
role = "rw_no_exec"

[principals.other]
role = "rw_no_exec"

[principals.confined]
role = "confined"

[roles.rw_no_exec]
allow = ["effect:read", "effect:write"]

[roles.confined]
allow = ["effect:read", "effect:write"]
paths = ["~/allowed"]
"#;

/// A laptop and a pi it reaches through the helper in `mode`, both with [`BACKGROUND_POLICY`].
fn background_nodes(mode: &str) -> (Home, Home) {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, mode, vec![])]);
    laptop.write_config("policy.toml", BACKGROUND_POLICY);
    pi.write_config("policy.toml", BACKGROUND_POLICY);
    (laptop, pi)
}

fn a_background_transfer_outlives_its_caller_and_its_progress_only_grows() {
    let (laptop, pi) = background_nodes("slow");
    // Start a background copy over an RPC session, close the calling session immediately, and
    // watch it finish through `job.list` and `job.wait` from another.
    let clip = data(2 * 1024 * 1024, 55);
    fs::write(laptop.home().join("Holiday.mp4"), &clip).unwrap();

    // Up before the copy starts, so that the copy cannot be over before anyone looks.
    let mut laptop_rpc = laptop.caller();
    assert_eq!(
        ok(&laptop_rpc.call("job.list", json!({})))["jobs"],
        json!([])
    );
    let mut rpc = laptop.session(&[]);
    rpc.send_json(&json!({
        "jsonrpc": "2.0",
        "id": "bg1",
        "method": "call",
        "params": {
            "tool": "fs.transfer",
            "args": {
                "from": "~/Holiday.mp4",
                "to": "pi:~/Holiday.mp4",
                "background": true
            }
        }
    }));
    let (reply, _) = rpc.reply_to(&json!("bg1"));
    let started = &reply["result"];
    let job_id = started["job"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["job"]["machine"], "laptop", "{reply}");
    // Disconnect the calling session right away!
    assert_eq!(rpc.finish(), 0);

    // Check `job.list` shows `kind: "transfer"` and readable `title`.
    let listed = ok(&laptop_rpc.call("job.list", json!({})));
    let summary = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == job_id)
        .expect("background transfer must appear in job.list");
    assert_eq!(summary["kind"], "transfer", "{summary}");
    assert_eq!(summary["title"], "Copy Holiday.mp4 to pi", "{summary}");

    // Its progress is monotonic, and its result is the one a foreground transfer gives.
    let (waited, events) = laptop_rpc.watch(
        "job.wait",
        json!({"id": &job_id, "timeout_s": PATIENCE.as_secs()}),
    );
    let waited = ok(&waited);
    assert_eq!(waited["state"], "succeeded", "{waited}");
    assert_eq!(waited["kind"], "transfer", "{waited}");
    assert_eq!(waited["title"], "Copy Holiday.mp4 to pi", "{waited}");
    assert_eq!(waited["result"]["kind"], "file", "{waited}");
    assert_eq!(waited["result"]["files_sent"], 1, "{waited}");
    assert_eq!(
        waited["result"]["bytes_sent"],
        clip.len() as u64,
        "{waited}"
    );
    assert_eq!(fs::read(pi.home().join("Holiday.mp4")).unwrap(), clip);

    let progress: Vec<(u64, u64)> = events
        .iter()
        .filter(|event| event["params"]["kind"] == "progress")
        .map(|event| {
            let done = &event["params"]["data"];
            (
                done["bytes_done"].as_u64().unwrap(),
                done["files_done"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(!progress.is_empty(), "no progress was reported: {events:?}");
    for pair in progress.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        assert!(
            after.0 >= before.0 && after.1 >= before.1,
            "progress went backwards: {before:?}, then {after:?}"
        );
    }
    assert!(
        waited["progress"]["bytes_done"].as_u64().unwrap() == clip.len() as u64,
        "{waited}"
    );
}

/// Cancelling needs no `effect:exec` for one's own transfer, which later goes on where it stopped.
fn a_background_transfer_is_cancelled_only_by_its_owner_and_resumes() {
    let (laptop, pi) = background_nodes("slow");
    let mut laptop_rpc = laptop.caller();
    let exec_started = ok(&laptop_rpc.call("job.start", json!({"argv": ["sleep", "30"]})));
    let exec_id = exec_started["id"].as_str().unwrap().to_owned();

    let huge = data(12 * 1024 * 1024, 77);
    fs::write(laptop.home().join("huge.bin"), &huge).unwrap();
    let mover_bg = ok(&laptop_rpc.transfer_as(
        "mover",
        json!({"from": "~/huge.bin", "to": "pi:~/huge.bin", "background": true}),
    ));
    let mover_job_id = mover_bg["job"]["id"].as_str().unwrap().to_owned();

    laptop_rpc.wait_until_moving("mover", &mover_job_id);
    // What was sent may still be on its way: wait for the partial file itself to have some of it.
    let part_path = pi.home().join("huge.bin.legion-part");
    wait_until("bytes reach the partial file", || {
        fs::metadata(&part_path).is_ok_and(|part| part.len() > 0)
    });

    // Another principal without `effect:exec` CANNOT cancel `mover`'s transfer job!
    let denied_other =
        refused(&laptop_rpc.call_as("other", "job.cancel", json!({"id": &mover_job_id})));
    assert_eq!(denied_other["code"], "denied", "{denied_other}");

    // `mover` CANNOT cancel an `exec` job!
    let denied_exec = refused(&laptop_rpc.call_as("mover", "job.cancel", json!({"id": &exec_id})));
    assert_eq!(denied_exec["code"], "denied", "{denied_exec}");

    // `mover` CAN cancel its OWN transfer job without `effect:exec`!
    let cancelled = ok(&laptop_rpc.call_as("mover", "job.cancel", json!({"id": &mover_job_id})));
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    // Clean up owner's sleep exec job.
    let _ = ok(&laptop_rpc.call("job.cancel", json!({"id": &exec_id})));

    // Partial file is kept on pi so restarting the same transfer resumes from > 0!
    assert!(
        part_path.exists(),
        "partial file should be kept after cancel"
    );
    let part_len = fs::metadata(&part_path).unwrap().len();
    assert!(
        part_len > 0 && part_len < huge.len() as u64,
        "part_len={part_len}"
    );

    // Use a fast node connector for the resume completion check.
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let resumed = ok(&laptop_rpc.transfer_as(
        "mover",
        json!({"from": "~/huge.bin", "to": "pi:~/huge.bin"}),
    ));
    assert_eq!(resumed["resumed_from"], part_len, "{resumed}");
    assert_eq!(fs::read(pi.home().join("huge.bin")).unwrap(), huge);
}

/// A role confined by `paths` cannot use a background transfer to read or write outside them.
fn a_background_transfer_stays_inside_the_paths_of_its_role() {
    let (laptop, pi) = background_nodes("node");
    let mut laptop_rpc = laptop.caller();
    fs::create_dir_all(laptop.home().join("allowed")).unwrap();
    fs::create_dir_all(pi.home().join("allowed")).unwrap();
    fs::write(laptop.home().join("allowed/ok.txt"), b"ok").unwrap();
    fs::write(laptop.home().join("outside.txt"), b"secret").unwrap();

    // Local read outside paths -> refused up front.
    let bad_local = refused(&laptop_rpc.transfer_as(
        "confined",
        json!({"from": "~/outside.txt", "to": "pi:~/allowed/stolen.txt", "background": true}),
    ));
    assert_eq!(bad_local["code"], "denied", "{bad_local}");
    assert!(!pi.home().join("allowed/stolen.txt").exists());

    // Remote write outside paths -> background job runs as `confined`, fails with `denied` on `pi`.
    let bad_remote_start = ok(&laptop_rpc.transfer_as(
        "confined",
        json!({"from": "~/allowed/ok.txt", "to": "pi:~/outside_dst.txt", "background": true}),
    ));
    let bad_remote_id = bad_remote_start["job"]["id"].as_str().unwrap().to_owned();
    let bad_remote_wait = ok(&laptop_rpc.call_as(
        "confined",
        "job.wait",
        json!({"id": &bad_remote_id, "timeout_s": 30}),
    ));
    assert_eq!(bad_remote_wait["state"], "failed", "{bad_remote_wait}");
    assert_eq!(
        bad_remote_wait["error"]["code"], "denied",
        "{bad_remote_wait}"
    );
    assert!(!pi.home().join("outside_dst.txt").exists());
}

fn favourites_two_node_convergence_auto_push_and_hostile_peer() {
    let tower = node("tower");
    let pi = node("pi");
    fleet(&tower, &[("pi", &pi, "node", vec![])]);
    fleet(&pi, &[("tower", &tower, "node", vec![])]);

    fs::create_dir_all(tower.home().join("photos")).unwrap();
    fs::write(tower.home().join("photos/beach.jpg"), b"jpg").unwrap();
    fs::write(pi.home().join("notes.md"), b"# notes").unwrap();

    // 1. `fav.add` on tower automatically pushes `favorites.toml` to pi with node authority.
    let added = ok(&call_tool(
        &tower,
        "fav.add",
        json!({
            "path": "~/photos/beach.jpg",
            "label": "Beach",
            "pinned": false
        }),
        &[],
    ));
    let id1 = added["entry"]["id"].as_str().unwrap().to_owned();
    assert_eq!(added["entry"]["machine"], "tower", "{added}");
    assert_eq!(added["entry"]["category"], "image", "{added}");
    assert_eq!(added["entry"]["exists"], true, "{added}");
    assert_eq!(added["fleet"]["pi"]["status"], "synced", "{added}");

    // pi sees the favourite immediately via `fav.list`!
    let pi_list = ok(&call_tool(&pi, "fav.list", json!({}), &[]));
    let entries = pi_list["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{pi_list}");
    assert_eq!(entries[0]["id"], id1);
    assert_eq!(entries[0]["label"], "Beach");
    assert!(entries[0].get("exists").is_none());

    // Add a second favourite on pi that tower will later remove while partitioned.
    let added2 = ok(&call_tool(
        &pi,
        "fav.add",
        json!({
            "path": "~/notes.md",
            "label": "Notes"
        }),
        &[],
    ));
    let id2 = added2["entry"]["id"].as_str().unwrap().to_owned();
    assert_eq!(added2["fleet"]["tower"]["status"], "synced", "{added2}");

    // 2. Partition both nodes (empty `fleet.toml`), make concurrent edits to the SAME entry (`id1`),
    //    plus a removal of `id2` on tower and a new entry on pi.
    tower.write_config("fleet.toml", "");
    pi.write_config("fleet.toml", "");

    // Wait past Windows's 15.6 ms system clock quantum so stamps are strictly newer.
    std::thread::sleep(Duration::from_millis(25));
    ok(&call_tool(
        &tower,
        "fav.set",
        json!({"id": &id1, "label": "Summer Beach"}),
        &[],
    ));
    ok(&call_tool(&tower, "fav.remove", json!({"id": &id2}), &[]));

    std::thread::sleep(Duration::from_millis(25));
    ok(&call_tool(
        &pi,
        "fav.set",
        json!({"id": &id1, "pinned": true}),
        &[],
    ));
    let added3 = ok(&call_tool(
        &pi,
        "fav.add",
        json!({"machine": "tower", "path": "~/photos", "kind": "dir", "pinned": true}),
        &[],
    ));
    let id3 = added3["entry"]["id"].as_str().unwrap().to_owned();

    // 3. Reconnect and sync `favorites.toml` via `fleet.sync direction=push`.
    fleet(&tower, &[("pi", &pi, "node", vec![])]);
    fleet(&pi, &[("tower", &tower, "node", vec![])]);

    let synced = ok(&call_tool(
        &tower,
        "fleet.sync",
        json!({"direction": "push", "documents": ["favorites.toml"]}),
        &[],
    ));
    assert_eq!(
        synced["results"]["pi"]["favorites.toml"]["status"], "pushed",
        "{synced}"
    );

    // Both nodes must have converged to identical `favorites.toml` containing:
    // - id1 with BOTH `label: "Summer Beach"` AND `pinned: true`
    // - id3 present
    // - id2 removed (tombstoned)
    let tower_toml = fs::read_to_string(config_of(&tower).join("favorites.toml")).unwrap();
    let pi_toml = fs::read_to_string(config_of(&pi).join("favorites.toml")).unwrap();
    assert_eq!(
        tower_toml, pi_toml,
        "nodes did not converge to identical favorites.toml"
    );

    let tower_after = ok(&call_tool(&tower, "fav.list", json!({}), &[]));
    let items = tower_after["entries"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{tower_after}");
    let item1 = items.iter().find(|e| e["id"] == id1).unwrap();
    assert_eq!(item1["label"], "Summer Beach", "{item1}");
    assert_eq!(item1["pinned"], true, "{item1}");
    assert!(items.iter().any(|e| e["id"] == id3), "{tower_after}");
    assert!(items.iter().all(|e| e["id"] != id2), "{tower_after}");

    // 4. Hostile peer payload sent to `config.write favorites.toml` is rejected without corrupting pi.
    let bad = refused(&call_tool(
        &pi,
        "config.write",
        json!({
            "document": "favorites.toml",
            "content": "version = 1\n[entries.evil]\nmachine = \"pi\"\npath = \"/tmp/../etc/passwd\"\nkind = \"file\"\npinned = false\nadded_at = \"2026-11-01T00:00:00.000Z\"\nadded_by = \"owner\"\nupdated_at = \"2026-11-01T00:00:00.000Z\"\nupdated_on = \"pi\"\nlabel_updated_at = \"2026-11-01T00:00:00.000Z\"\nlabel_updated_on = \"pi\"\npinned_updated_at = \"2026-11-01T00:00:00.000Z\"\npinned_updated_on = \"pi\"\n"
        }),
        &[],
    ));
    assert_eq!(bad["code"], "failed", "{bad}");
    assert!(bad["message"].as_str().unwrap().contains("`..`"), "{bad}");
    assert_eq!(
        fs::read_to_string(config_of(&pi).join("favorites.toml")).unwrap(),
        pi_toml
    );
}

#[cfg(feature = "move-between-places")]
fn move_same_file_aliases_symlinks_hardlinks_and_case_normalization_rename() {
    let laptop = node("laptop");
    // Register `twin` in `fleet.toml` pointing at `laptop`'s OWN home & config (same-machine alias).
    fleet(&laptop, &[("twin", &laptop, "node", vec![])]);

    // 1. Single-file move onto same file via fleet alias `twin`: MUST be refused, file intact!
    let payload = b"only-copy-must-never-be-deleted";
    fs::write(laptop.home().join("only-copy.bin"), payload).unwrap();
    let err = refused(&transfer(
        &laptop,
        json!({"from": "~/only-copy.bin", "to": "twin:~/only-copy.bin", "move": true}),
        &[],
    ));
    assert_eq!(err["code"], "invalid_args", "{err}");
    assert_eq!(
        fs::read(laptop.home().join("only-copy.bin")).unwrap(),
        payload,
        "only-copy.bin must remain intact after refused alias move"
    );

    // 2. Directory tree move onto itself and onto its own subtree via alias `twin`: MUST be refused!
    let tree = laptop.home().join("alias_tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    fs::write(tree.join("root.txt"), b"root-data").unwrap();
    fs::write(tree.join("sub/leaf.txt"), b"leaf-data").unwrap();

    let err_same_tree = refused(&transfer(
        &laptop,
        json!({"from": "~/alias_tree", "to": "twin:~/alias_tree", "move": true}),
        &[],
    ));
    assert_eq!(err_same_tree["code"], "invalid_args", "{err_same_tree}");
    assert_eq!(fs::read(tree.join("root.txt")).unwrap(), b"root-data");
    assert_eq!(fs::read(tree.join("sub/leaf.txt")).unwrap(), b"leaf-data");

    let err_subtree = refused(&transfer(
        &laptop,
        json!({"from": "~/alias_tree", "to": "twin:~/alias_tree/sub/inside", "move": true}),
        &[],
    ));
    assert_eq!(err_subtree["code"], "invalid_args", "{err_subtree}");
    assert_eq!(fs::read(tree.join("root.txt")).unwrap(), b"root-data");
    assert_eq!(fs::read(tree.join("sub/leaf.txt")).unwrap(), b"leaf-data");

    // 3. Same-node hard link, symlink, and symlinked parent directory: ALL refused!
    let hl_orig = laptop.home().join("hl_orig.bin");
    let hl_link = laptop.home().join("hl_link.bin");
    fs::write(&hl_orig, b"hardlink-data").unwrap();
    fs::hard_link(&hl_orig, &hl_link).unwrap();
    let err_hl = refused(&transfer(
        &laptop,
        json!({"from": "~/hl_orig.bin", "to": "~/hl_link.bin", "move": true}),
        &[],
    ));
    assert_eq!(err_hl["code"], "invalid_args", "{err_hl}");
    assert_eq!(fs::read(&hl_orig).unwrap(), b"hardlink-data");
    assert_eq!(fs::read(&hl_link).unwrap(), b"hardlink-data");

    #[cfg(unix)]
    {
        let sym_orig = laptop.home().join("sym_orig.bin");
        let sym_link = laptop.home().join("sym_link.bin");
        fs::write(&sym_orig, b"symlink-data").unwrap();
        std::os::unix::fs::symlink(&sym_orig, &sym_link).unwrap();
        let err_sym = refused(&transfer(
            &laptop,
            json!({"from": "~/sym_orig.bin", "to": "~/sym_link.bin", "move": true}),
            &[],
        ));
        assert_eq!(err_sym["code"], "invalid_args", "{err_sym}");
        assert_eq!(fs::read(&sym_orig).unwrap(), b"symlink-data");

        let real_dir = laptop.home().join("real_dir");
        let link_dir = laptop.home().join("link_dir");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(real_dir.join("inside.txt"), b"inside-data").unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let err_dir_sym = refused(&transfer(
            &laptop,
            json!({"from": "~/real_dir/inside.txt", "to": "~/link_dir/inside.txt", "move": true}),
            &[],
        ));
        assert_eq!(err_dir_sym["code"], "invalid_args", "{err_dir_sym}");
        assert_eq!(
            fs::read(real_dir.join("inside.txt")).unwrap(),
            b"inside-data"
        );

        let err_tree_sym = refused(&transfer(
            &laptop,
            json!({"from": "~/real_dir", "to": "~/link_dir", "move": true}),
            &[],
        ));
        assert_eq!(err_tree_sym["code"], "invalid_args", "{err_tree_sym}");
        assert_eq!(
            fs::read(real_dir.join("inside.txt")).unwrap(),
            b"inside-data"
        );
    }

    // 4. Case-only and Unicode-normalization-only renames via both `fs.transfer` (`move: true`)
    // and `stream` `rename`, verifying the resulting directory entry's exact spelling by listing
    // the directory rather than relying on `exists()`.
    let dir_entry_names = |dir: PathBuf| -> Vec<Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().as_encoded_bytes().to_vec())
            .collect()
    };

    // Probe whether this runner's temp volume is case-insensitive and/or Unicode-normalizing.
    fs::write(laptop.home().join("FsCaseProbe.tmp"), b"").unwrap();
    let host_case_insensitive = fs::symlink_metadata(laptop.home().join("fscaseprobe.tmp")).is_ok();
    let _ = fs::remove_file(laptop.home().join("FsCaseProbe.tmp"));

    fs::write(laptop.home().join("FsNormProbe-e\u{0301}.tmp"), b"").unwrap();
    let host_unicode_normalizing =
        fs::symlink_metadata(laptop.home().join("FsNormProbe-\u{00e9}.tmp")).is_ok();
    let _ = fs::remove_file(laptop.home().join("FsNormProbe-e\u{0301}.tmp"));

    // 4a. ASCII case-only rename via `stream` `rename`: strictly limited to same-file
    // case/normalization renames. On case-insensitive volumes this succeeds and ends with the exact
    // requested spelling `report.txt`; on case-sensitive volumes `Report.txt` and `report.txt` are
    // distinct entries so `stream` `rename` refuses with `invalid_args`.
    fs::write(laptop.home().join("Report.txt"), b"report-contents").unwrap();
    let rename_raw = stream_request_raw(
        &laptop,
        json!({"op": "rename", "from": "~/Report.txt", "to": "~/report.txt"}),
    );
    if host_case_insensitive {
        assert_eq!(rename_raw["ok"], true, "{rename_raw}");
        let names = dir_entry_names(laptop.home());
        assert!(
            names.iter().any(|n| n == b"report.txt"),
            "expected exact 'report.txt' in dir listing"
        );
        assert!(
            !names.iter().any(|n| n == b"Report.txt"),
            "old spelling 'Report.txt' still present in dir listing"
        );
        assert_eq!(
            fs::read(laptop.home().join("report.txt")).unwrap(),
            b"report-contents"
        );
    } else {
        assert_eq!(
            rename_raw["error"]["code"], "invalid_args",
            "case-sensitive host must refuse distinct stream rename: {rename_raw}"
        );
        // Move `Report.txt` -> `report.txt` via `fs.transfer` (`move: true`) for step 4b.
        ok(&transfer(
            &laptop,
            json!({"from": "~/Report.txt", "to": "~/report.txt", "move": true}),
            &[],
        ));
    }

    // 4b. ASCII case-only rename via `fs.transfer` (`move: true`): on case-insensitive volumes
    // (Windows NTFS, default macOS APFS) this takes the atomic folding-rename path (`renamed`
    // populated); on case-sensitive volumes it moves normally. Either way the directory entry ends
    // spelled `Report.txt` and `report.txt` is gone.
    let moved_case = ok(&transfer(
        &laptop,
        json!({"from": "~/report.txt", "to": "~/Report.txt", "move": true}),
        &[],
    ));
    assert_eq!(moved_case["moved"], true, "{moved_case}");
    if host_case_insensitive {
        assert_eq!(
            moved_case["renamed"],
            json!([{"from": "~/report.txt", "to": "~/Report.txt"}]),
            "case-insensitive host must use folding rename: {moved_case}"
        );
    }
    let names = dir_entry_names(laptop.home());
    assert!(names.iter().any(|n| n == b"Report.txt"));
    assert!(!names.iter().any(|n| n == b"report.txt"));
    assert_eq!(
        fs::read(laptop.home().join("Report.txt")).unwrap(),
        b"report-contents"
    );

    // 4c. Identical byte-for-byte spelling is always refused as renaming/moving onto itself.
    let self_rename = stream_request_raw(
        &laptop,
        json!({"op": "rename", "from": "~/Report.txt", "to": "~/Report.txt"}),
    );
    assert_eq!(
        self_rename["error"]["code"], "invalid_args",
        "{self_rename}"
    );
    let self_move = refused(&transfer(
        &laptop,
        json!({"from": "~/Report.txt", "to": "~/Report.txt", "move": true}),
        &[],
    ));
    assert_eq!(self_move["code"], "invalid_args", "{self_move}");
    assert_eq!(
        fs::read(laptop.home().join("Report.txt")).unwrap(),
        b"report-contents"
    );

    // 4d. Non-ASCII case rename (`Ärger.txt` -> `ärger.txt`) via `fs.transfer` (`move: true`).
    let upper_umlaut = "\u{00c4}rger.txt";
    let lower_umlaut = "\u{00e4}rger.txt";
    fs::write(laptop.home().join(upper_umlaut), b"umlaut-contents").unwrap();
    let umlaut_moved = ok(&transfer(
        &laptop,
        json!({"from": format!("~/{upper_umlaut}"), "to": format!("~/{lower_umlaut}"), "move": true}),
        &[],
    ));
    assert_eq!(umlaut_moved["moved"], true, "{umlaut_moved}");
    let names = dir_entry_names(laptop.home());
    assert!(
        names.iter().any(|n| n == lower_umlaut.as_bytes()),
        "expected exact '{lower_umlaut}' in dir listing"
    );
    assert!(!names.iter().any(|n| n == upper_umlaut.as_bytes()));
    assert_eq!(
        fs::read(laptop.home().join(lower_umlaut)).unwrap(),
        b"umlaut-contents"
    );

    // 4d2. Case-only renames of an empty folder, a folder holding only subfolders, a folder with
    // files, and a single file inside clean parent directories with no sibling regular files.
    let dir_cases = laptop.home().join("case_dir_tests");
    fs::create_dir_all(dir_cases.join("p1/EmptyDir")).unwrap();
    fs::create_dir_all(dir_cases.join("p2/FolderOfFolders/SubA/SubB")).unwrap();
    fs::create_dir_all(dir_cases.join("p3/FolderWithFiles")).unwrap();
    fs::write(dir_cases.join("p3/FolderWithFiles/doc.txt"), b"inside").unwrap();
    fs::create_dir_all(dir_cases.join("p4")).unwrap();
    fs::write(dir_cases.join("p4/SoloFile.txt"), b"solo").unwrap();

    for (rel_from, rel_to, expected_kind, parent_rel, expected_name) in [
        (
            "~/case_dir_tests/p1/EmptyDir",
            "~/case_dir_tests/p1/emptydir",
            "tree",
            "case_dir_tests/p1",
            "emptydir",
        ),
        (
            "~/case_dir_tests/p2/FolderOfFolders",
            "~/case_dir_tests/p2/folderoffolders",
            "tree",
            "case_dir_tests/p2",
            "folderoffolders",
        ),
        (
            "~/case_dir_tests/p3/FolderWithFiles",
            "~/case_dir_tests/p3/folderwithfiles",
            "tree",
            "case_dir_tests/p3",
            "folderwithfiles",
        ),
        (
            "~/case_dir_tests/p4/SoloFile.txt",
            "~/case_dir_tests/p4/solofile.txt",
            "file",
            "case_dir_tests/p4",
            "solofile.txt",
        ),
    ] {
        let moved = ok(&transfer(
            &laptop,
            json!({"from": rel_from, "to": rel_to, "move": true}),
            &[],
        ));
        assert_eq!(moved["moved"], true, "{rel_from} -> {rel_to}: {moved}");
        assert_eq!(moved["kind"], expected_kind, "{moved}");
        if host_case_insensitive {
            assert_eq!(
                moved["renamed"],
                json!([{"from": rel_from, "to": rel_to}]),
                "case-insensitive host must use folding rename for {rel_from}: {moved}"
            );
        }
        let entries = dir_entry_names(laptop.home().join(parent_rel));
        assert!(
            entries.iter().any(|n| n == expected_name.as_bytes()),
            "expected {expected_name} in {parent_rel}: {entries:?}"
        );
    }
    assert!(dir_cases.join("p2/folderoffolders/SubA/SubB").is_dir());
    assert_eq!(
        fs::read(dir_cases.join("p3/folderwithfiles/doc.txt")).unwrap(),
        b"inside"
    );
    assert_eq!(
        fs::read(dir_cases.join("p4/solofile.txt")).unwrap(),
        b"solo"
    );

    // 4d3. Even when `stat` leaves `case_insensitive` and `parent_case_insensitive` unknown
    // (`None`) on a remote peer, `fs.transfer --move` asks `probe_write action="behavior"` rather
    // than assuming case-sensitivity, so renaming an empty folder on a case-folding volume works.
    let vfat_peer = node("vfatbox");
    fleet(
        &laptop,
        &[("vfatbox", &vfat_peer, "unknown-casefold-peer", vec![])],
    );
    let remote_renamed = ok(&transfer(
        &laptop,
        json!({
            "from": "vfatbox:~/EmptyDir",
            "to": "vfatbox:~/emptydir",
            "move": true,
        }),
        &[],
    ));
    assert_eq!(remote_renamed["moved"], true, "{remote_renamed}");
    assert_eq!(remote_renamed["kind"], "tree", "{remote_renamed}");
    assert_eq!(
        remote_renamed["renamed"],
        json!([{"from": "~/EmptyDir", "to": "~/emptydir"}]),
        "{remote_renamed}"
    );

    // 4e. Unicode normalization rename (NFD `cafe\u{0301}.txt` -> NFC `caf\u{00e9}.txt`) via
    // `fs.transfer` (`move: true`) and back via `stream` `rename`.
    let nfd_name = "cafe\u{0301}.txt";
    let nfc_name = "caf\u{00e9}.txt";
    fs::write(laptop.home().join(nfd_name), b"unicode-contents").unwrap();
    let unicode_moved = ok(&transfer(
        &laptop,
        json!({"from": format!("~/{nfd_name}"), "to": format!("~/{nfc_name}"), "move": true}),
        &[],
    ));
    assert_eq!(unicode_moved["moved"], true, "{unicode_moved}");
    if host_unicode_normalizing {
        assert_eq!(
            unicode_moved["renamed"],
            json!([{"from": format!("~/{nfd_name}"), "to": format!("~/{nfc_name}")}]),
            "Unicode-normalizing host must use folding rename: {unicode_moved}"
        );
    }
    let names = dir_entry_names(laptop.home());
    assert!(
        names.iter().any(|n| n == nfc_name.as_bytes()),
        "expected exact NFC '{nfc_name}' in dir listing"
    );
    assert!(!names.iter().any(|n| n == nfd_name.as_bytes()));
    assert_eq!(
        fs::read(laptop.home().join(nfc_name)).unwrap(),
        b"unicode-contents"
    );

    let unicode_back = stream_request_raw(
        &laptop,
        json!({"op": "rename", "from": format!("~/{nfc_name}"), "to": format!("~/{nfd_name}")}),
    );
    if host_unicode_normalizing {
        assert_eq!(unicode_back["ok"], true, "{unicode_back}");
        let names = dir_entry_names(laptop.home());
        assert!(names.iter().any(|n| n == nfd_name.as_bytes()));
        assert!(!names.iter().any(|n| n == nfc_name.as_bytes()));
    } else {
        assert_eq!(
            unicode_back["error"]["code"], "invalid_args",
            "non-normalizing host must refuse distinct stream rename: {unicode_back}"
        );
    }

    // 4f. On case-sensitive volumes (Linux, case-sensitive APFS):
    // - Two distinct files whose names differ only in case are NOT a folding rename: `stream`
    //   `rename` refuses with `invalid_args`, and `fs.transfer` follows `if_exists`.
    // - Two hardlinks whose names differ only in case are distinct links to the same file, so both
    //   `fs.transfer` (`move: true`) and `stream` `rename` must refuse with `invalid_args`.
    if !host_case_insensitive {
        fs::write(laptop.home().join("CaseA.txt"), b"upper-file").unwrap();
        fs::write(laptop.home().join("casea.txt"), b"lower-file").unwrap();
        let conflict_rename = stream_request_raw(
            &laptop,
            json!({"op": "rename", "from": "~/CaseA.txt", "to": "~/casea.txt"}),
        );
        assert_eq!(
            conflict_rename["error"]["code"], "invalid_args",
            "{conflict_rename}"
        );
        let fail_move = refused(&transfer(
            &laptop,
            json!({"from": "~/CaseA.txt", "to": "~/casea.txt", "move": true, "if_exists": "fail"}),
            &[],
        ));
        assert_eq!(fail_move["code"], "exists", "{fail_move}");
        assert_eq!(
            fs::read(laptop.home().join("CaseA.txt")).unwrap(),
            b"upper-file"
        );
        assert_eq!(
            fs::read(laptop.home().join("casea.txt")).unwrap(),
            b"lower-file"
        );

        let replace_move = ok(&transfer(
            &laptop,
            json!({"from": "~/CaseA.txt", "to": "~/casea.txt", "move": true, "if_exists": "replace"}),
            &[],
        ));
        assert_eq!(replace_move["moved"], true, "{replace_move}");
        assert_eq!(
            fs::read(laptop.home().join("casea.txt")).unwrap(),
            b"upper-file"
        );
        assert!(!laptop.home().join("CaseA.txt").exists());

        fs::write(laptop.home().join("HardCase.txt"), b"hard-body").unwrap();
        fs::hard_link(
            laptop.home().join("HardCase.txt"),
            laptop.home().join("hardcase.txt"),
        )
        .unwrap();
        let hl_move = refused(&transfer(
            &laptop,
            json!({"from": "~/HardCase.txt", "to": "~/hardcase.txt", "move": true}),
            &[],
        ));
        assert_eq!(hl_move["code"], "invalid_args", "{hl_move}");
        let hl_rename = stream_request_raw(
            &laptop,
            json!({"op": "rename", "from": "~/HardCase.txt", "to": "~/hardcase.txt"}),
        );
        assert_eq!(hl_rename["error"]["code"], "invalid_args", "{hl_rename}");
        assert_eq!(
            fs::read(laptop.home().join("HardCase.txt")).unwrap(),
            b"hard-body"
        );
        assert_eq!(
            fs::read(laptop.home().join("hardcase.txt")).unwrap(),
            b"hard-body"
        );
    }
}

fn stream_request_raw(target: &Home, mut header: Value) -> Value {
    if let Some(obj) = header.as_object_mut() {
        obj.entry("protocol").or_insert_with(|| json!(1));
    }
    let mut child = Command::new(LEGION_BIN)
        .arg("stream")
        .env("LEGION_HOME", target.state().parent().unwrap())
        .env("HOME", target.home())
        .env("USERPROFILE", target.home())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{header}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 2, "expected greeting + reply: {stdout}");
    serde_json::from_str(lines[1]).unwrap()
}

fn stream_request(target: &Home, header: Value) -> Value {
    let reply = stream_request_raw(target, header);
    assert!(reply.get("error").is_none(), "stream failed: {reply}");
    reply
}

fn older_v1_peer_copies_work_and_new_features_are_refused() {
    let laptop = node("laptop");
    let old_pi = node("old_pi");
    fleet(&laptop, &[("old_pi", &old_pi, "legacy-v1", vec![])]);
    let mut laptop_rpc = laptop.caller();

    // 1. Plain single-file copy in both directions keeps working against a v1 peer without caps.
    fs::write(laptop.home().join("plain.txt"), b"from-new").unwrap();
    let pushed =
        ok(&laptop_rpc.transfer(json!({"from": "~/plain.txt", "to": "old_pi:~/plain.txt"})));
    assert_eq!(pushed["files_sent"], 1, "{pushed}");
    assert_eq!(
        fs::read(old_pi.home().join("plain.txt")).unwrap(),
        b"from-new"
    );

    fs::write(old_pi.home().join("from_old.txt"), b"from-old").unwrap();
    let pulled =
        ok(&laptop_rpc.transfer(json!({"from": "old_pi:~/from_old.txt", "to": "~/from_old.txt"})));
    assert_eq!(pulled["files_sent"], 1, "{pulled}");
    assert_eq!(
        fs::read(laptop.home().join("from_old.txt")).unwrap(),
        b"from-old"
    );

    // Plain tree copy also works.
    let src_dir = laptop.home().join("plain_dir");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.txt"), b"tree-a").unwrap();
    let tree_ok =
        ok(&laptop_rpc.transfer(json!({"from": "~/plain_dir", "to": "old_pi:~/plain_dir"})));
    assert_eq!(tree_ok["files_sent"], 1, "{tree_ok}");
    assert_eq!(
        fs::read(old_pi.home().join("plain_dir/a.txt")).unwrap(),
        b"tree-a"
    );

    // Also where a link goes, though the peer does not say where its folders really are.
    #[cfg(unix)]
    for (from, to, target) in [
        ("~/plain_dir", "old_pi:~/with_link", &old_pi),
        ("old_pi:~/plain_dir", "~/with_link", &laptop),
    ] {
        let there = target.home().join("with_link");
        fs::create_dir(&there).unwrap();
        std::os::unix::fs::symlink("nowhere", there.join("link")).unwrap();
        ok(&laptop_rpc.transfer(json!({"from": from, "to": to, "delete": true})));
        assert_eq!(names_in(&there), ["a.txt"], "{to}");
    }

    // 2. Every `if_exists` mode other than `replace` is refused with `unsupported`, naming `old_pi`.
    fs::write(laptop.home().join("updated.txt"), b"new-body").unwrap();
    for mode in ["fail", "skip", "rename"] {
        let err = refused(&laptop_rpc.transfer(
            json!({"from": "~/updated.txt", "to": "old_pi:~/plain.txt", "if_exists": mode}),
        ));
        assert_eq!(err["code"], "unsupported", "mode={mode}: {err}");
        assert_eq!(err["machine"], "old_pi", "mode={mode}: {err}");
        assert!(
            err["message"].as_str().unwrap().contains("old_pi"),
            "mode={mode}: {err}"
        );
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains(&format!("if_exists={mode}")),
            "expected lowercase if_exists={mode} in error message: {err}"
        );
        assert_eq!(
            fs::read(old_pi.home().join("plain.txt")).unwrap(),
            b"from-new",
            "old_pi destination must stay untouched on mode={mode}"
        );
    }

    // 3. `move: true` is refused in BOTH directions with `unsupported`, naming `old_pi`, and leaves
    //    both source and destination untouched.
    #[cfg(feature = "move-between-places")]
    {
        let err_push_move = refused(&laptop_rpc.transfer(
            json!({"from": "~/updated.txt", "to": "old_pi:~/moved_to_old.txt", "move": true}),
        ));
        assert_eq!(err_push_move["code"], "unsupported", "{err_push_move}");
        assert_eq!(err_push_move["machine"], "old_pi", "{err_push_move}");
        assert!(laptop.home().join("updated.txt").exists());
        assert!(!old_pi.home().join("moved_to_old.txt").exists());

        let err_pull_move = refused(&laptop_rpc.transfer(
            json!({"from": "old_pi:~/from_old.txt", "to": "~/moved_from_old.txt", "move": true}),
        ));
        assert_eq!(err_pull_move["code"], "unsupported", "{err_pull_move}");
        assert_eq!(err_pull_move["machine"], "old_pi", "{err_pull_move}");
        assert!(old_pi.home().join("from_old.txt").exists());
        assert!(!laptop.home().join("moved_from_old.txt").exists());
    }
}

/// What `laptop` and `pi` allow until a test takes some of it away.
const REVOCATION_POLICY: &str = r#"
[principals.write_only]
role = "write_only"

[principals.rev_bg]
role = "mover"

[principals.stream_rev]
role = "mover"

[principals."device:phone"]
role = "mover"
device = "abcdef0123456789abcdef0123456789"

[roles.write_only]
allow = ["effect:read", "effect:write"]

[roles.mover]
allow = ["effect:read", "effect:write"]

[roles.ro]
allow = ["effect:read"]
"#;

/// A laptop and a pi it reaches through the helper in `mode`, both with [`REVOCATION_POLICY`].
fn revocation_nodes(mode: &str, extra: Vec<String>) -> (Home, Home) {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, mode, extra)]);
    laptop.write_config("policy.toml", REVOCATION_POLICY);
    pi.write_config("policy.toml", REVOCATION_POLICY);
    (laptop, pi)
}

#[cfg(feature = "move-between-places")]
fn a_background_move_needs_the_right_to_delete_the_source() {
    let (laptop, _pi) = revocation_nodes("node", vec![]);
    let mut laptop_rpc = laptop.caller();
    fs::write(laptop.home().join("no_destroy.bin"), b"keep-me").unwrap();
    let err_destroy = refused(&laptop_rpc.transfer_as(
        "write_only",
        json!({
            "from": "~/no_destroy.bin",
            "to": "pi:~/no_destroy.bin",
            "move": true,
            "background": true
        }),
    ));
    assert_eq!(err_destroy["code"], "denied", "{err_destroy}");
    assert!(laptop.home().join("no_destroy.bin").exists());
}

/// `device.remove` cancels the background transfer a paired device has running.
fn removing_a_device_stops_its_background_transfer() {
    let (laptop, _pi) = revocation_nodes("slow", vec![]);
    let pairing_id = "abcdef0123456789abcdef0123456789";
    let auth_keys_path = laptop.home().join(".ssh/authorized_keys");
    fs::create_dir_all(auth_keys_path.parent().unwrap()).unwrap();
    fs::write(&auth_keys_path, "").unwrap();
    laptop.write_config(
        "node.toml",
        &format!(
            "name = \"laptop\"\n[devices]\nauthorized_keys = {:?}\n",
            auth_keys_path.to_string_lossy()
        ),
    );
    laptop.write_config(
        "devices.toml",
        &format!(
            r#"
version = 1

[devices.{pairing_id}]
name = "phone"
principal = "device:phone"
role = "mover"
public_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
paired_at = "2026-11-01T00:00:00Z"
paired_on = "laptop"
updated_at = "2026-11-01T00:00:00Z"
updated_on = "laptop"
name_updated_at = "2026-11-01T00:00:00Z"
name_updated_on = "laptop"
role_updated_at = "2026-11-01T00:00:00Z"
role_updated_on = "laptop"
"#
        ),
    );
    // Reconcile `authorized_keys` from `devices.toml` so `legion gate` accepts the paired key.
    let mut laptop_rpc = laptop.caller();
    ok(&laptop_rpc.call("device.list", json!({})));
    let big = data(12 * 1024 * 1024, 91);
    fs::write(laptop.home().join("phone_big.bin"), &big).unwrap();

    // Start the background transfer through `legion gate --home <dir> --as device:phone --device phone --pairing <id>`.
    let rpc_cmd = remote_command(RemoteOs::Unix, Subcommand::Rpc, None).unwrap();
    let mut gate_child = Command::new(LEGION_BIN)
        .args([
            "gate",
            "--home",
            laptop.state().parent().unwrap().to_str().unwrap(),
            "--as",
            "device:phone",
            "--device",
            "phone",
            "--pairing",
            pairing_id,
        ])
        .env("LEGION_HOME", laptop.state().parent().unwrap())
        .env("HOME", laptop.home())
        .env("USERPROFILE", laptop.home())
        .env("SSH_ORIGINAL_COMMAND", &rpc_cmd)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut gate_in = gate_child.stdin.take().unwrap();
    let mut gate_out = BufReader::new(gate_child.stdout.take().unwrap());
    writeln!(
        gate_in,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": "g1",
            "method": "call",
            "params": {
                "tool": "fs.transfer",
                "args": {
                    "from": "~/phone_big.bin",
                    "to": "pi:~/phone_big.bin",
                    "background": true
                }
            }
        })
    )
    .unwrap();
    gate_in.flush().unwrap();
    let mut line = String::new();
    gate_out.read_line(&mut line).unwrap();
    drop(gate_in);
    let mut gate_err = String::new();
    let _ = gate_child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut gate_err);
    let _ = gate_child.wait();
    let gate_reply: Value = serde_json::from_str(&line)
        .unwrap_or_else(|e| panic!("gate failed ({e}): stdout={line:?} stderr={gate_err:?}"));
    let phone_job_id = gate_reply["result"]["job"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("gate start failed: {gate_reply}"))
        .to_owned();

    laptop_rpc.wait_until_moving("owner", &phone_job_id);

    // Owner removes `phone`: background transfer MUST be cancelled immediately and NOT left running!
    let removed = ok(&laptop_rpc.call("device.remove", json!({"name": "phone"})));
    assert_eq!(removed["removed"], true, "{removed}");
    assert!(
        removed["jobs_left_running"]
            .as_array()
            .unwrap()
            .iter()
            .all(|id| id != &phone_job_id),
        "transfer job should not be left running after device.remove: {removed}"
    );
    let st_after_remove = ok(&laptop_rpc.call("job.status", json!({"id": &phone_job_id})));
    assert_eq!(st_after_remove["state"], "cancelled", "{st_after_remove}");
}

/// `config.write policy.toml` cancels the running transfer of a principal it takes the right from.
fn downgrading_a_role_stops_its_background_transfer() {
    let (laptop, _pi) = revocation_nodes("slow", vec![]);
    let mut laptop_rpc = laptop.caller();
    fs::write(laptop.home().join("big.bin"), data(12 * 1024 * 1024, 91)).unwrap();
    let bg_rev = ok(&laptop_rpc.transfer_as(
        "rev_bg",
        json!({
            "from": "~/big.bin",
            "to": "pi:~/rev_bg.bin",
            "background": true
        }),
    ));
    let rev_job_id = bg_rev["job"]["id"].as_str().unwrap().to_owned();
    laptop_rpc.wait_until_moving("owner", &rev_job_id);
    let downgraded_policy = REVOCATION_POLICY.replace(
        "[principals.rev_bg]\nrole = \"mover\"",
        "[principals.rev_bg]\nrole = \"ro\"",
    );
    ok(&laptop_rpc.call(
        "config.write",
        json!({"document": "policy.toml", "content": downgraded_policy}),
    ));
    let st_after_policy =
        ok(&laptop_rpc.call("job.wait", json!({"id": &rev_job_id, "timeout_s": 30})));
    assert_eq!(st_after_policy["state"], "cancelled", "{st_after_policy}");
}

/// The receiving end checks the policy again every 2 seconds, however little arrives: at about
/// 4 KiB/s the check that comes every 4 MiB is a quarter of an hour away.
fn revoking_a_role_stops_a_slow_put() {
    let (laptop, pi) = revocation_nodes("very-slow", vec![]);
    let mut laptop_rpc = laptop.caller();
    let slow_body = data(2 * 1024 * 1024, 92);
    fs::write(laptop.home().join("stream_rev.bin"), &slow_body).unwrap();
    let bg_stream = ok(&laptop_rpc.transfer_as(
        "stream_rev",
        json!({
            "from": "~/stream_rev.bin",
            "to": "pi:~/stream_rev.bin",
            "background": true
        }),
    ));
    let stream_job_id = bg_stream["job"]["id"].as_str().unwrap().to_owned();
    let part = pi.home().join("stream_rev.bin.legion-part");
    wait_until("the partial file grows", || {
        fs::metadata(&part).is_ok_and(|part| part.len() >= 2 * 1024)
    });
    // Revoke `stream_rev`'s write permission on `pi` while the slow stream (~4 KiB/s) is
    // mid-flight (nowhere near 4 MiB).
    let revoked_at = Instant::now();
    pi.write_config(
        "policy.toml",
        &REVOCATION_POLICY.replace(
            "[principals.stream_rev]\nrole = \"mover\"",
            "[principals.stream_rev]\nrole = \"ro\"",
        ),
    );
    let stream_done =
        ok(&laptop_rpc.call("job.wait", json!({"id": &stream_job_id, "timeout_s": 20})));
    assert_eq!(stream_done["state"], "failed", "{stream_done}");
    assert_eq!(stream_done["error"]["code"], "denied", "{stream_done}");
    assert!(
        revoked_at.elapsed() < Duration::from_secs(18),
        "slow-link revocation took too long: {:?}",
        revoked_at.elapsed()
    );
    assert!(
        fs::metadata(&part).map_or(0, |m| m.len()) < 512 * 1024,
        "slow-link revocation must fire on the 2s timer long before 4 MiB"
    );
    assert!(!pi.home().join("stream_rev.bin").exists());
}

/// The sending end does the same.
fn revoking_a_role_stops_a_slow_get() {
    let (laptop, pi) = revocation_nodes("very-slow", vec![]);
    let mut laptop_rpc = laptop.caller();
    let slow_body = data(2 * 1024 * 1024, 92);
    fs::write(pi.home().join("pull_rev.bin"), &slow_body).unwrap();
    let bg_pull = ok(&laptop_rpc.transfer_as(
        "stream_rev",
        json!({
            "from": "pi:~/pull_rev.bin",
            "to": "~/pull_rev.bin",
            "background": true
        }),
    ));
    let pull_job_id = bg_pull["job"]["id"].as_str().unwrap().to_owned();
    let pull_part = laptop.home().join("pull_rev.bin.legion-part");
    wait_until("the partial file grows", || {
        fs::metadata(&pull_part).is_ok_and(|part| part.len() >= 2 * 1024)
    });
    let pull_revoked_at = Instant::now();
    // Remove `stream_rev` from `pi`'s policy so `get` on `pi` is denied mid-stream!
    pi.write_config(
        "policy.toml",
        &REVOCATION_POLICY.replace("[principals.stream_rev]\nrole = \"mover\"", ""),
    );
    let pull_done = ok(&laptop_rpc.call("job.wait", json!({"id": &pull_job_id, "timeout_s": 20})));
    assert_eq!(pull_done["state"], "failed", "{pull_done}");
    assert!(
        pull_revoked_at.elapsed() < Duration::from_secs(18),
        "slow-link get revocation took too long: {:?}",
        pull_revoked_at.elapsed()
    );
    assert!(
        fs::metadata(&pull_part).map_or(0, |m| m.len()) < 512 * 1024,
        "slow-link get revocation must fire on the 2s timer long before 4 MiB"
    );
    assert!(!laptop.home().join("pull_rev.bin").exists());
}

/// A stream on which nothing moves at all stops as well.
fn revoking_a_role_stops_a_stalled_put() {
    let scratch = tempfile::tempdir().unwrap();
    let stall_marker = scratch.path().join("stall.marker");
    let (laptop, pi) = revocation_nodes(
        "stall-put",
        vec![
            stall_marker.to_string_lossy().into_owned(),
            (16 * 1024).to_string(),
        ],
    );
    let mut laptop_rpc = laptop.caller();
    let slow_body = data(2 * 1024 * 1024, 92);
    fs::write(laptop.home().join("stream_rev.bin"), &slow_body).unwrap();
    let bg_stall = ok(&laptop_rpc.transfer_as(
        "stream_rev",
        json!({
            "from": "~/stream_rev.bin",
            "to": "pi:~/stalled.bin",
            "background": true
        }),
    ));
    let stall_job_id = bg_stall["job"]["id"].as_str().unwrap().to_owned();
    wait_until("the put stalls", || stall_marker.exists());
    let stall_revoked_at = Instant::now();
    pi.write_config(
        "policy.toml",
        &REVOCATION_POLICY.replace(
            "[principals.stream_rev]\nrole = \"mover\"",
            "[principals.stream_rev]\nrole = \"ro\"",
        ),
    );
    let stall_done =
        ok(&laptop_rpc.call("job.wait", json!({"id": &stall_job_id, "timeout_s": 20})));
    assert_eq!(stall_done["state"], "failed", "{stall_done}");
    assert_eq!(stall_done["error"]["code"], "denied", "{stall_done}");
    assert!(
        stall_revoked_at.elapsed() < Duration::from_secs(18),
        "stalled-stream revocation took too long: {:?}",
        stall_revoked_at.elapsed()
    );
    assert!(!pi.home().join("stalled.bin").exists());
}

/// A `policy.toml` that does not parse allows nothing, so what is running stops.
fn a_policy_that_does_not_parse_stops_a_background_transfer() {
    let (laptop, _pi) = revocation_nodes("slow", vec![]);
    let mut laptop_rpc = laptop.caller();
    fs::write(laptop.home().join("big.bin"), data(12 * 1024 * 1024, 91)).unwrap();
    let bg_corrupt = ok(&laptop_rpc.transfer_as(
        "stream_rev",
        json!({
            "from": "~/big.bin",
            "to": "pi:~/corrupt_policy.bin",
            "background": true
        }),
    ));
    let corrupt_job_id = bg_corrupt["job"]["id"].as_str().unwrap().to_owned();
    laptop_rpc.wait_until_moving("owner", &corrupt_job_id);
    laptop.write_config("policy.toml", "not valid [ toml ===\n");
    // Restore valid policy ONLY after verifying the job stopped; inspect status via direct read
    // or wait for exit file because `job.wait` itself parses policy.toml.
    let job_dir = laptop.state().join("jobs").join(&corrupt_job_id);
    wait_until(
        "the transfer fails closed on an unparsable policy.toml",
        || job_dir.join("exit.json").exists(),
    );
    laptop.write_config("policy.toml", REVOCATION_POLICY);
    let corrupt_done = ok(&laptop_rpc.call("job.status", json!({"id": &corrupt_job_id})));
    assert!(
        matches!(corrupt_done["state"].as_str(), Some("cancelled" | "failed")),
        "corrupt policy.toml must stop the transfer job: {corrupt_done}"
    );
}

fn stale_partial_restart_reports_honest_per_attempt_progress() {
    let laptop = node("laptop");
    let pi = node("pi");
    let cut_marker = laptop.home().join("restart-cut.marker");
    fleet(
        &laptop,
        &[(
            "pi",
            &pi,
            "cut",
            vec![
                cut_marker.to_string_lossy().into_owned(),
                (64 * 1024).to_string(),
            ],
        )],
    );

    let body = data(128 * 1024, 99);
    fs::write(laptop.home().join("restart.bin"), &body).unwrap();
    // First transfer is cut at 64 KiB so `pi` creates a real `.legion-part` plus its state-dir
    // metadata sidecar (leaving ZERO `.lock` or `.meta` files in `pi`'s user folder).
    let _ = refused(&transfer(
        &laptop,
        json!({"from": "~/restart.bin", "to": "pi:~/restart.bin"}),
        &[],
    ));
    let part = pi.home().join("restart.bin.legion-part");
    assert!(part.exists(), "expected partial file after cut transfer");
    assert!(
        !pi.home().join("restart.bin.legion-part.meta").exists(),
        "meta sidecar must live in state dir, not user folder"
    );
    assert!(
        !pi.home().join("restart.bin.legion-part.lock").exists(),
        "lock sidecar must live in state dir, not user folder"
    );
    // Corrupt the partial bytes in place so attempt 1 resumes from 64 KiB, detects the hash
    // mismatch on finish, and retries cleanly on attempt 2 from offset 0.
    let part_len = fs::metadata(&part).unwrap().len() as usize;
    fs::write(&part, vec![0xAA; part_len]).unwrap();

    let started = ok(&transfer(
        &laptop,
        json!({
            "from": "~/restart.bin",
            "to": "pi:~/restart.bin",
            "background": true
        }),
        &[],
    ));
    let job_id = started["job"]["id"].as_str().unwrap().to_owned();
    let waited = ok(&call_tool(
        &laptop,
        "job.wait",
        json!({"id": &job_id, "timeout_s": 30}),
        &[],
    ));
    assert_eq!(waited["state"], "succeeded", "{waited}");
    assert_eq!(waited["progress"]["attempt"], 2, "{waited}");
    assert_eq!(
        waited["progress"]["bytes_done"],
        body.len() as u64,
        "{waited}"
    );
    assert_eq!(fs::read(pi.home().join("restart.bin")).unwrap(), body);
}

#[cfg(feature = "move-between-places")]
fn move_tree_shared_subfolder_and_inconclusive_probe_keep_source() {
    let laptop = node("laptop");

    // 1. Real Linux bind-mounted subfolder inside a same-node tree move (`dst/shared` bind-mounted
    //    to `src/shared` in an unprivileged user+mount namespace): `src` and `dst` are distinct
    //    roots on the same machine, yet `src/shared` and `dst/shared` are the exact same
    //    directory. Probing every directory pair MUST detect `SameDirectory` for `shared`, keep
    //    `shared/vital.txt` intact, still move distinct `other/ok.txt`, and report both folders!
    #[cfg(target_os = "linux")]
    {
        let can_unshare = Command::new("unshare")
            .args(["-rm", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if can_unshare {
            let src = laptop.home().join("bind_src");
            let dst = laptop.home().join("bind_dst");
            fs::create_dir_all(src.join("shared")).unwrap();
            fs::create_dir_all(src.join("other")).unwrap();
            fs::create_dir_all(dst.join("shared")).unwrap();
            fs::write(src.join("shared/vital.txt"), b"bind-mount-must-survive").unwrap();
            fs::write(src.join("other/ok.txt"), b"move-me").unwrap();

            let script = r#"
                set -euo pipefail
                mount --bind "$1" "$2"
                "$3" fs.transfer from=~/bind_src to=~/bind_dst move=true --json
            "#;
            let out = Command::new("unshare")
                .args([
                    "-rm",
                    "bash",
                    "-c",
                    script,
                    "--",
                    src.join("shared").to_str().unwrap(),
                    dst.join("shared").to_str().unwrap(),
                    LEGION_BIN,
                ])
                .env("LEGION_HOME", legion_home_of(&laptop))
                .env("HOME", laptop.home())
                .env("USERPROFILE", laptop.home())
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "bind-mount tree move failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let moved: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                fs::read(src.join("shared/vital.txt")).unwrap(),
                b"bind-mount-must-survive",
                "bind-mounted subfolder file MUST survive tree move: {moved}"
            );
            assert_eq!(
                fs::read(dst.join("other/ok.txt")).unwrap(),
                b"move-me",
                "distinct subfolder file should be moved: {moved}"
            );
            assert!(!src.join("other/ok.txt").exists());
            let skipped = moved["skipped"].as_array().unwrap();
            assert!(
                skipped.iter().any(|entry| {
                    let reason = entry["reason"].as_str().unwrap_or("");
                    reason.contains("bind_src/shared") && reason.contains("bind_dst/shared")
                }),
                "skipped must name both bind-mounted folders: {moved}"
            );
        }
    }

    // 2. Cross-platform inconclusive probe (probe returns `dir: null, marker: null`):
    //    NEVER treat unknown as distinct! Both copy and source stay intact and the report names
    //    the folders that could not be told apart (both single-file and tree moves).
    let pi_inc = node("pi_inc");
    fleet(
        &laptop,
        &[("pi_inc", &pi_inc, "inconclusive-probe", vec![])],
    );

    fs::write(laptop.home().join("inc_one.txt"), b"keep-both-single").unwrap();
    let single_inc = ok(&transfer(
        &laptop,
        json!({"from": "~/inc_one.txt", "to": "pi_inc:~/inc_one.txt", "move": true}),
        &[],
    ));
    assert_eq!(
        single_inc["source_removed"].as_u64().unwrap_or(0),
        0,
        "{single_inc}"
    );
    assert_eq!(
        fs::read(laptop.home().join("inc_one.txt")).unwrap(),
        b"keep-both-single"
    );
    assert_eq!(
        fs::read(pi_inc.home().join("inc_one.txt")).unwrap(),
        b"keep-both-single"
    );
    assert!(
        single_inc["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["reason"]
                .as_str()
                .unwrap_or("")
                .contains("could not be proven distinct")),
        "expected inconclusive reason in single-file skipped: {single_inc}"
    );

    let inc_src = laptop.home().join("inc_tree");
    fs::create_dir_all(inc_src.join("sub")).unwrap();
    fs::write(inc_src.join("sub/keep.txt"), b"keep-both-tree").unwrap();
    let tree_inc = ok(&transfer(
        &laptop,
        json!({"from": "~/inc_tree", "to": "pi_inc:~/inc_tree", "move": true}),
        &[],
    ));
    assert_eq!(
        tree_inc["source_removed"].as_u64().unwrap_or(0),
        0,
        "{tree_inc}"
    );
    assert_eq!(
        fs::read(inc_src.join("sub/keep.txt")).unwrap(),
        b"keep-both-tree"
    );
    assert_eq!(
        fs::read(pi_inc.home().join("inc_tree/sub/keep.txt")).unwrap(),
        b"keep-both-tree"
    );
    assert!(
        tree_inc["skipped"].as_array().unwrap().iter().any(|entry| {
            let reason = entry["reason"].as_str().unwrap_or("");
            reason.contains("inc_tree/sub") && reason.contains("could not be proven distinct")
        }),
        "skipped must name both folders that could not be told apart: {tree_inc}"
    );

    // 2b. Network file system peer (`network_fs: "nfs"`): even when the probe marker is not seen
    //     on the source (e.g. cached NFS listing on a shared mount), BOTH a normal copy-move AND
    //     an identical-content move treat the pair as inconclusive, keeping the source and stating
    //     the network file system reason.
    let pi_nfs = node("pi_nfs");
    fleet(&laptop, &[("pi_nfs", &pi_nfs, "network-fs-peer", vec![])]);

    fs::write(laptop.home().join("nfs_copy.txt"), b"nfs-payload").unwrap();
    let nfs_moved = ok(&transfer(
        &laptop,
        json!({"from": "~/nfs_copy.txt", "to": "pi_nfs:~/nfs_copy.txt", "move": true}),
        &[],
    ));
    assert_eq!(nfs_moved["files_sent"], 1, "{nfs_moved}");
    assert_eq!(
        nfs_moved["source_removed"].as_u64().unwrap_or(0),
        0,
        "network fs move must keep source: {nfs_moved}"
    );
    assert_eq!(
        fs::read(laptop.home().join("nfs_copy.txt")).unwrap(),
        b"nfs-payload"
    );
    assert_eq!(
        fs::read(pi_nfs.home().join("nfs_copy.txt")).unwrap(),
        b"nfs-payload"
    );
    assert!(
        nfs_moved["skipped"].as_array().unwrap().iter().any(|e| {
            let r = e["reason"].as_str().unwrap_or("");
            r.contains("network file system") && r.contains("nfs")
        }),
        "expected network file system reason in skipped: {nfs_moved}"
    );

    // Identical-content branch (file already exists on destination with exact same bytes):
    // must STILL keep source instead of deleting the only copy on a shared mount!
    let nfs_same = ok(&transfer(
        &laptop,
        json!({"from": "~/nfs_copy.txt", "to": "pi_nfs:~/nfs_copy.txt", "move": true}),
        &[],
    ));
    assert_eq!(nfs_same["files_unchanged"], 1, "{nfs_same}");
    assert_eq!(
        nfs_same["source_removed"].as_u64().unwrap_or(0),
        0,
        "identical-content move on network fs must keep source: {nfs_same}"
    );
    assert_eq!(
        fs::read(laptop.home().join("nfs_copy.txt")).unwrap(),
        b"nfs-payload"
    );
    assert!(
        nfs_same["skipped"].as_array().unwrap().iter().any(|e| {
            let r = e["reason"].as_str().unwrap_or("");
            r.contains("network file system") && r.contains("nfs")
        }),
        "expected network file system reason on identical-content move: {nfs_same}"
    );

    // 2c. Unknown filesystem locality (`fs_locality: {"kind":"unknown",...}`, e.g. `fuse.mergerfs`):
    //     only proven-local filesystems may conclude distinctness; `Unknown` keeps the source and
    //     states the reason.
    let pi_unk = node("pi_unk");
    fleet(&laptop, &[("pi_unk", &pi_unk, "unknown-fs-peer", vec![])]);
    fs::write(laptop.home().join("unk_copy.txt"), b"unknown-fs-payload").unwrap();
    let unk_moved = ok(&transfer(
        &laptop,
        json!({"from": "~/unk_copy.txt", "to": "pi_unk:~/unk_copy.txt", "move": true}),
        &[],
    ));
    assert_eq!(unk_moved["files_sent"], 1, "{unk_moved}");
    assert_eq!(
        unk_moved["source_removed"].as_u64().unwrap_or(0),
        0,
        "unknown fs move must keep source: {unk_moved}"
    );
    assert_eq!(
        fs::read(laptop.home().join("unk_copy.txt")).unwrap(),
        b"unknown-fs-payload"
    );
    assert_eq!(
        fs::read(pi_unk.home().join("unk_copy.txt")).unwrap(),
        b"unknown-fs-payload"
    );
    assert!(
        unk_moved["skipped"].as_array().unwrap().iter().any(|e| {
            let r = e["reason"].as_str().unwrap_or("");
            r.contains("fuse.mergerfs") && r.contains("local file system")
        }),
        "expected unknown fs reason in skipped: {unk_moved}"
    );

    // 2d. Unconfirmed held probe marker (peer exits without replying `{"held":true}` to
    //     `"confirm\n"`): move treats the pair as inconclusive and keeps the source.
    let pi_unconf = node("pi_unconf");
    fleet(
        &laptop,
        &[("pi_unconf", &pi_unconf, "unconfirmed-probe-peer", vec![])],
    );
    fs::write(
        laptop.home().join("unconf_copy.txt"),
        b"unconfirmed-payload",
    )
    .unwrap();
    let unconf_moved = ok(&transfer(
        &laptop,
        json!({"from": "~/unconf_copy.txt", "to": "pi_unconf:~/unconf_copy.txt", "move": true}),
        &[],
    ));
    assert_eq!(unconf_moved["files_sent"], 1, "{unconf_moved}");
    assert_eq!(
        unconf_moved["source_removed"].as_u64().unwrap_or(0),
        0,
        "unconfirmed held probe must keep source: {unconf_moved}"
    );
    assert_eq!(
        fs::read(laptop.home().join("unconf_copy.txt")).unwrap(),
        b"unconfirmed-payload"
    );
    assert_eq!(
        fs::read(pi_unconf.home().join("unconf_copy.txt")).unwrap(),
        b"unconfirmed-payload"
    );
    assert!(
        unconf_moved["skipped"].as_array().unwrap().iter().any(|e| {
            let r = e["reason"].as_str().unwrap_or("");
            r.contains("probe marker") && r.contains("not confirmed held")
        }),
        "expected unconfirmed probe reason in skipped: {unconf_moved}"
    );

    // 3. Real OS read-only destination subfolder (Unix): `already_verified` matches the file in
    //    `dst/ro_sub`, `probe_write` fails with permission denied -> inconclusive -> source kept!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let src = laptop.home().join("inc_src");
        let dst = laptop.home().join("inc_dst");
        fs::create_dir_all(src.join("ro_sub")).unwrap();
        fs::create_dir_all(dst.join("ro_sub")).unwrap();
        fs::write(src.join("ro_sub/keep.txt"), b"same-content").unwrap();
        fs::write(dst.join("ro_sub/keep.txt"), b"same-content").unwrap();
        fs::set_permissions(dst.join("ro_sub"), fs::Permissions::from_mode(0o555)).unwrap();

        let moved = ok(&transfer(
            &laptop,
            json!({"from": "~/inc_src", "to": "~/inc_dst", "move": true}),
            &[],
        ));
        let _ = fs::set_permissions(dst.join("ro_sub"), fs::Permissions::from_mode(0o755));

        assert_eq!(
            fs::read(src.join("ro_sub/keep.txt")).unwrap(),
            b"same-content",
            "inconclusive probe MUST keep source file intact: {moved}"
        );
        assert_eq!(
            fs::read(dst.join("ro_sub/keep.txt")).unwrap(),
            b"same-content",
            "destination copy must also stay intact: {moved}"
        );
        assert_eq!(moved["source_removed"].as_u64().unwrap_or(0), 0, "{moved}");
        let skipped = moved["skipped"].as_array().unwrap();
        assert!(
            skipped.iter().any(|entry| {
                let reason = entry["reason"].as_str().unwrap_or("");
                reason.contains("inc_src/ro_sub") && reason.contains("inc_dst/ro_sub")
            }),
            "skipped must name both folders that could not be told apart: {moved}"
        );
    }
}

/// The fleet has a second name for the node itself, so that only the marker can show that the
/// destination is a folder of the source. There is a file where the source has a folder, which would
/// be removed to make room before anything is sent.
#[cfg(feature = "move-between-places")]
fn a_move_into_its_own_source_under_another_name_changes_nothing() {
    let laptop = node("laptop");
    let src = laptop.home().join("src");
    let (named, twin) = ("~/src", "twin:~/src");
    let same = "refer to the same";
    let unknown = "could not be checked whether the destination is a part of the source";
    let one = "are one machine, and the destination is the source or inside it";
    for (mode, extra, folders, from, to, said) in [
        // The boot they report tells, and no marker is needed.
        ("node", None, 1, twin, named, one),
        ("node", None, 1, named, twin, one),
        ("few-probed", Some(0), 1, twin, named, one),
        // Without that, as where a folder is shared, the marker does.
        ("other-boot:node", None, 1, twin, named, same),
        ("other-boot:node", None, 1, named, twin, same),
        // It could not be asked, or was no answer.
        ("other-boot:few-probed", Some(0), 1, twin, named, unknown),
        (
            "other-boot:inconclusive-probe",
            None,
            1,
            named,
            twin,
            unknown,
        ),
        // It was seen, which is an answer wherever it was.
        ("other-boot:network-fs-peer", None, 1, named, twin, same),
        ("other-boot:unknown-fs-peer", None, 1, named, twin, same),
        // It is gone by the time it is looked for, or just not yet.
        (
            "other-boot:unconfirmed-probe-peer",
            None,
            1,
            named,
            twin,
            "Cannot move",
        ),
        // It is in the last of more folders than are asked about at once.
        (
            "other-boot:few-probed",
            Some(20_000),
            20_001,
            twin,
            named,
            same,
        ),
    ] {
        let extra = extra.iter().map(i32::to_string).collect();
        fleet(&laptop, &[("twin", &laptop, mode, extra)]);
        for at in 0..folders {
            fs::create_dir_all(src.join(format!("a/{at}"))).unwrap();
        }
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/a"), b"only here").unwrap();
        // A folder that is left out of the move is still a part of the source.
        for exclude in [json!([]), json!(["sub/"])] {
            let error = refused(&transfer(
                &laptop,
                json!({"from": from, "to": format!("{to}/sub"), "move": true, "exclude": exclude}),
                &[],
            ));
            let what = format!("{mode}, {folders} folders, without {exclude}: {error}");
            assert!(error["message"].as_str().unwrap().contains(said), "{what}");
            assert_eq!(fs::read(src.join("sub/a")).unwrap(), b"only here", "{what}");
            assert_eq!(names_in(&src), ["a", "sub"], "{what}");
            assert_eq!(names_in(&src.join("sub")), ["a"], "{what}");
        }
    }

    // The destination is in a folder that can be entered and not listed. Root lists it, and then
    // the marker is seen there.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fleet(&laptop, &[("twin", &laptop, "other-boot:node", vec![])]);
        let src = laptop.home().join("closed");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a/file"), b"x").unwrap();
        fs::create_dir_all(src.join("hidden/sub")).unwrap();
        fs::write(src.join("hidden/sub/a"), b"only here").unwrap();
        let mode = |bits| {
            fs::set_permissions(src.join("hidden"), fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o311);
        let listed = fs::read_dir(src.join("hidden")).is_ok();
        let error = refused(&transfer(
            &laptop,
            json!({"from": "twin:~/closed", "to": "~/closed/hidden/sub", "move": true}),
            &[],
        ));
        mode(0o755);
        let message = error["message"].as_str().unwrap();
        let said = if listed {
            same
        } else {
            "hidden on twin could not be listed"
        };
        assert!(message.contains(said), "{error}");
        assert_eq!(fs::read(src.join("hidden/sub/a")).unwrap(), b"only here");
        assert_eq!(fs::read(src.join("a/file")).unwrap(), b"x");
    }
}

/// Into a directory that is new nothing is replaced, so the copy is made where the source cannot be
/// told from the destination. That each pair of folders is distinct must not remove it afterwards.
#[cfg(feature = "move-between-places")]
fn a_move_that_cannot_be_told_from_its_source_keeps_all_of_it() {
    let laptop = node("laptop");
    fleet(
        &laptop,
        &[(
            "twin",
            &laptop,
            "other-boot:few-probed",
            vec!["0".to_owned()],
        )],
    );
    let src = laptop.home().join("src");
    fs::create_dir_all(src.join("a")).unwrap();
    fs::create_dir_all(src.join("empty")).unwrap();
    // Not one beside the folders, which would keep the empty one too.
    fs::write(src.join("a/file"), b"file").unwrap();
    for to in ["~/src/dst", "~/elsewhere"] {
        let moved = ok(&transfer(
            &laptop,
            json!({"from": "twin:~/src", "to": to, "move": true, "exclude": ["dst/"]}),
            &[],
        ));
        assert_eq!(moved["source_removed"].as_u64().unwrap_or(0), 0, "{moved}");
        assert!(
            moved["skipped"].as_array().unwrap().iter().any(|entry| {
                let reason = entry["reason"].as_str().unwrap();
                entry["path"] == "~/src"
                    && reason.contains("could not be proven distinct")
                    && reason.contains("Too many folders")
            }),
            "{moved}"
        );
        for root in [src.clone(), laptop.home().join(&to[2..])] {
            assert_eq!(fs::read(root.join("a/file")).unwrap(), b"file", "{moved}");
            assert!(root.join("empty").is_dir(), "{moved}");
        }
    }
}

/// Every pattern goes to both ends, which would refuse the list without saying what it is a list of.
fn too_many_exclude_patterns_are_refused_by_name() {
    let (laptop, pi) = (node("laptop"), node("pi"));
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    fs::create_dir(laptop.home().join("src")).unwrap();
    for name in ["keep", "19999"] {
        fs::write(laptop.home().join("src").join(name), b"x").unwrap();
    }
    // More than a command line holds.
    let mut caller = laptop.caller();
    let patterns = |count: usize| (0..count).map(|at| at.to_string()).collect::<Vec<_>>();
    let args =
        |exclude: Vec<String>| json!({"from": "~/src", "to": "pi:~/dst", "exclude": exclude});
    let long = vec!["x".repeat(4 * 1024 * 1024 + 1)];
    for (exclude, background) in [
        (patterns(20_001), false),
        (long, false),
        (patterns(20_001), true),
    ] {
        let mut args = args(exclude);
        args["background"] = json!(background);
        let error = refused(&caller.transfer(args));
        assert_eq!(error["code"], "invalid_args", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.starts_with("exclude has "), "{message}");
        assert!(
            error["hint"].as_str().unwrap().contains("wider patterns"),
            "{error}"
        );
    }
    assert!(stream_lines(&laptop).is_empty() && stream_lines(&pi).is_empty());
    ok(&caller.transfer(args(patterns(20_000))));
    assert_eq!(caller.finish(), 0);
    assert_eq!(names_in(&pi.home().join("dst")), ["keep"]);
}

fn both_ends_log_where_a_long_list_of_names_belongs() {
    let (laptop, pi) = (node("laptop"), node("pi"));
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    fs::create_dir(laptop.home().join("src")).unwrap();
    for at in 0..600 {
        fs::write(laptop.home().join(format!("src/{at:030}")), b"x").unwrap();
    }
    ok(&transfer(
        &laptop,
        json!({"from": "~/src", "to": "pi:~/dst"}),
        &[],
    ));
    for home in [&laptop, &pi] {
        let audit = home.audit();
        let unpack =
            |line: &&Value| line["tool"] == "stream.unpack" && line["args"]["entries"] == 600;
        let line = audit
            .iter()
            .find(unpack)
            .unwrap_or_else(|| panic!("{audit:?}"));
        assert_eq!(line["args"]["root"], "~/dst", "{line}");
    }
}

#[cfg(feature = "move-between-places")]
fn crossing_moves_same_node_and_two_nodes_never_lose_data() {
    let payload = b"identical-crossing-move-payload-must-survive";

    // 1. Same-node crossing moves: `p/a -> q/a` and `q/a -> p/a` simultaneously for 20 rounds.
    let laptop = node("laptop");
    fs::create_dir_all(laptop.home().join("p")).unwrap();
    fs::create_dir_all(laptop.home().join("q")).unwrap();
    let p_a = laptop.home().join("p/a.bin");
    let q_a = laptop.home().join("q/a.bin");

    for round in 0..20 {
        fs::write(&p_a, payload).unwrap();
        fs::write(&q_a, payload).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (r1, r2) = std::thread::scope(|scope| {
            let h1 = scope.spawn(|| {
                barrier.wait();
                transfer(
                    &laptop,
                    json!({"from": "~/p/a.bin", "to": "~/q/a.bin", "move": true}),
                    &[],
                )
            });
            let h2 = scope.spawn(|| {
                barrier.wait();
                transfer(
                    &laptop,
                    json!({"from": "~/q/a.bin", "to": "~/p/a.bin", "move": true}),
                    &[],
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        let p_ok = fs::read(&p_a).ok().as_deref() == Some(payload.as_slice());
        let q_ok = fs::read(&q_a).ok().as_deref() == Some(payload.as_slice());
        assert!(
            p_ok || q_ok,
            "same-node crossing move round {round} lost BOTH copies! r1={} / {} r2={} / {}",
            r1.stdout,
            r1.stderr,
            r2.stdout,
            r2.stderr
        );
    }

    // 2. Two-node crossing moves: `laptop:~/c/a -> pi:~/c/a` and `pi:~/c/a -> laptop:~/c/a`
    //    simultaneously for 12 rounds.
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    fleet(&pi, &[("laptop", &laptop, "node", vec![])]);
    fs::create_dir_all(laptop.home().join("c")).unwrap();
    fs::create_dir_all(pi.home().join("c")).unwrap();
    let la = laptop.home().join("c/a.bin");
    let pa = pi.home().join("c/a.bin");

    for round in 0..12 {
        fs::write(&la, payload).unwrap();
        fs::write(&pa, payload).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (r1, r2) = std::thread::scope(|scope| {
            let h1 = scope.spawn(|| {
                barrier.wait();
                transfer(
                    &laptop,
                    json!({"from": "~/c/a.bin", "to": "pi:~/c/a.bin", "move": true}),
                    &[],
                )
            });
            let h2 = scope.spawn(|| {
                barrier.wait();
                transfer(
                    &pi,
                    json!({"from": "~/c/a.bin", "to": "laptop:~/c/a.bin", "move": true}),
                    &[],
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        let l_ok = fs::read(&la).ok().as_deref() == Some(payload.as_slice());
        let p_ok = fs::read(&pa).ok().as_deref() == Some(payload.as_slice());
        assert!(
            l_ok || p_ok,
            "two-node crossing move round {round} lost BOTH copies! r1={} / {} r2={} / {}",
            r1.stdout,
            r1.stderr,
            r2.stdout,
            r2.stderr
        );
    }
}

fn stream_rename_privilege_and_visible_interrupted_recovery() {
    let laptop = node("laptop");
    laptop.write_config(
        "policy.toml",
        r#"
[principals.nonadmin]
role = "power"

[roles.power]
allow = ["effect:read", "effect:write", "effect:destroy"]
"#,
    );
    fs::create_dir_all(laptop.home().join(".config")).unwrap();
    fs::write(laptop.home().join(".config/policy.toml"), b"keep-config").unwrap();
    fs::write(laptop.home().join("plain.txt"), b"keep-plain").unwrap();

    // 1. Non-admin with read+write+destroy cannot use stream `rename` on `~/.config`, `~`, or
    //    distinct entries (`plain.txt -> other.txt`).
    let run_as = |header: Value| -> Value {
        let mut h = header;
        h["protocol"] = json!(1);
        let mut child = Command::new(LEGION_BIN)
            .args(["stream", "--as", "nonadmin"])
            .env("LEGION_HOME", legion_home_of(&laptop))
            .env("HOME", laptop.home())
            .env("USERPROFILE", laptop.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "{h}").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        serde_json::from_str(lines[1]).unwrap()
    };

    let r_cfg = run_as(json!({"op": "rename", "from": "~/.config", "to": "~/.config2"}));
    assert_eq!(r_cfg["error"]["code"], "denied", "{r_cfg}");
    assert!(laptop.home().join(".config/policy.toml").exists());

    let parent_home2 = laptop
        .home()
        .parent()
        .unwrap()
        .join("home2")
        .to_string_lossy()
        .into_owned();
    let r_home = run_as(json!({"op": "rename", "from": "~", "to": parent_home2}));
    assert_eq!(r_home["error"]["code"], "denied", "{r_home}");

    let r_distinct = run_as(json!({"op": "rename", "from": "~/plain.txt", "to": "~/other.txt"}));
    assert_eq!(r_distinct["error"]["code"], "invalid_args", "{r_distinct}");
    assert!(laptop.home().join("plain.txt").exists());
    assert!(!laptop.home().join("other.txt").exists());

    // 2. Simulated interrupted two-step rename: visible `legion-renaming-*` file + state-dir
    //    intent JSON. Read operations (`stat`, `manifest`, copying *from* `rec`) must touch
    //    nothing, while a write operation into `rec` (`fs.transfer` writing to `rec`) recovers it
    //    cleanly to `target.txt` and clears the intent record!
    let rec_dir = laptop.home().join("rec");
    fs::create_dir_all(&rec_dir).unwrap();
    let temp_name = "legion-renaming-999-1-Target.txt";
    fs::write(rec_dir.join(temp_name), b"recovered-body").unwrap();
    fs::write(rec_dir.join("seed.txt"), b"seed-data").unwrap();
    let renames_dir = laptop.state().join("xfer").join("renames");
    fs::create_dir_all(&renames_dir).unwrap();
    let intent_path = renames_dir.join("test-intent.json");
    fs::write(
        &intent_path,
        serde_json::to_vec(&json!({
            "parent": rec_dir.to_string_lossy(),
            "from_name": "Target.txt",
            "temp_name": temp_name,
            "to_name": "target.txt",
        }))
        .unwrap(),
    )
    .unwrap();

    // `stat` and `manifest` are reads and must NOT recover or modify `rec`.
    let st = stream_request(&laptop, json!({"op": "stat", "path": "~/rec/target.txt"}));
    assert_eq!(st["kind"], "missing", "{st}");
    assert!(rec_dir.join(temp_name).exists());
    assert!(!rec_dir.join("target.txt").exists());
    assert!(intent_path.exists());

    let _ = stream_request(&laptop, json!({"op": "manifest", "root": "~/rec"}));
    assert!(rec_dir.join(temp_name).exists());
    assert!(!rec_dir.join("target.txt").exists());
    assert!(intent_path.exists());

    // Copying *from* `~/rec` (source side) must NOT mutate `~/rec`.
    ok(&transfer(
        &laptop,
        json!({"from": "~/rec", "to": "~/rec_copy"}),
        &[],
    ));
    assert!(rec_dir.join(temp_name).exists());
    assert!(!rec_dir.join("target.txt").exists());
    assert!(intent_path.exists());

    // Writing *into* `~/rec` (`fs.transfer` writing a file there) DOES recover `target.txt`!
    fs::write(laptop.home().join("incoming.txt"), b"hello").unwrap();
    ok(&transfer(
        &laptop,
        json!({"from": "~/incoming.txt", "to": "~/rec/incoming.txt"}),
        &[],
    ));
    assert_eq!(
        fs::read(rec_dir.join("target.txt")).unwrap(),
        b"recovered-body"
    );
    assert!(!rec_dir.join(temp_name).exists());
    assert!(!intent_path.exists());
}

#[cfg(not(feature = "move-between-places"))]
fn move_between_places_is_refused_and_unadvertised() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    fs::write(laptop.home().join("note.txt"), b"keep-original").unwrap();

    let expected_msg =
        "Moving is not available yet. Copy it, check the copy, then delete the original.";

    // 1. Foreground, dry-run, and background `fs.transfer` with `move: true` are all refused
    //    before copying anything or spawning a job.
    for extra in [
        json!({}),
        json!({"dry_run": true}),
        json!({"background": true}),
    ] {
        let mut args = json!({
            "from": "~/note.txt",
            "to": "pi:~/note.txt",
            "move": true,
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        let err = refused(&transfer(&laptop, args, &[]));
        assert_eq!(err["code"], "unsupported", "{err}");
        assert_eq!(err["message"], expected_msg, "{err}");
    }
    assert_eq!(
        fs::read(laptop.home().join("note.txt")).unwrap(),
        b"keep-original"
    );
    assert!(!pi.home().join("note.txt").exists());
    let jobs = ok(&call_tool(&laptop, "job.list", json!({}), &[]));
    assert!(
        jobs["jobs"].as_array().unwrap().is_empty(),
        "refused background move must not create any job: {jobs}"
    );

    // 2. Tool catalog omits `move` from `fs.transfer`'s schema properties.
    let tools_out = laptop.run(&["tools", "--json"]);
    assert_eq!(
        tools_out.code, 0,
        "tools --json failed: stdout={} stderr={}",
        tools_out.stdout, tools_out.stderr
    );
    let tools: Value = serde_json::from_str(&tools_out.stdout).unwrap();
    let transfer_spec = tools
        .as_array()
        .or_else(|| tools.get("tools").and_then(Value::as_array))
        .unwrap()
        .iter()
        .find(|t| t["name"] == "fs.transfer")
        .unwrap();
    let props = transfer_spec["input_schema"]["properties"]
        .as_object()
        .unwrap();
    assert!(
        !props.contains_key("move"),
        "default build must not advertise move in fs.transfer schema: {props:?}"
    );

    // 3. Direct `legion stream` refuses move-only ops and conditional move `delete` fields.
    for mut header in [
        json!({"op": "lock", "paths": ["~/note.txt"]}),
        json!({"op": "probe_write", "action": "create", "dir": "~"}),
        json!({"op": "probe_read", "dir": "~", "marker": ".legion-move-probe-x.tmp"}),
        json!({"op": "delete", "root": "~/note.txt", "names": [], "remove_root": true}),
        json!({"op": "delete", "root": "~/note.txt", "names": [], "expect_root_hash": "blake3:0000000000000000000000000000000000000000000000000000000000000000"}),
    ] {
        header["protocol"] = json!(1);
        let mut child = Command::new(LEGION_BIN)
            .arg("stream")
            .env("LEGION_HOME", legion_home_of(&laptop))
            .env("HOME", laptop.home())
            .env("USERPROFILE", laptop.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "{header}").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            !out.status.success(),
            "expected stream refusal for {header}"
        );
        let reply = first_reply(&out.stdout);
        assert_eq!(reply["error"]["code"], "unsupported", "{reply}");
    }
    assert!(laptop.home().join("note.txt").exists());
}

#[cfg(feature = "move-between-places")]
fn move_lock_long_hash_pinning_renewal_lost_lock_and_sigstop() {
    let run_transfer_env = |who: &Home, args_val: Value, envs: &[(&str, &str)]| -> Run {
        let args_text = args_val.to_string();
        let mut cmd = Command::new(LEGION_BIN);
        cmd.args(["fs.transfer", "--args", &args_text, "--json"])
            .env("LEGION_HOME", legion_home_of(who))
            .env("HOME", who.home())
            .env("USERPROFILE", who.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    };

    // A holder renews its lock every third of the lease, and loses it when the disk keeps it from
    // that for as long as the rest: a lease of 400 ms was too short beside other tests' writes.

    let lost_its_lock = |run: &Run| {
        run.code == 1
            && run.json()["message"]
                .as_str()
                .is_some_and(|message| message.contains("because the move lock expired"))
    };

    // 1. Reproduced data-loss race: F and D start identical; hashing F during `delete` takes three
    //    times the lease of the lock. Move A (`F -> D`) starts first; past the lease, while A is
    //    still hashing, Move B (`D -> F`) attempts to acquire `[F, D]`.
    //    Move B MUST receive `conflict` because A's background renewer + `delete` pin hold the
    //    lock, and at the end exact 1 copy (`D`) exists with full payload (never both deleted!).
    let payload = b"must-never-lose-both-copies-under-slow-hash";
    let deadline = Instant::now() + PATIENCE;
    let (laptop, f_path, d_path, out_a, out_b) = loop {
        let laptop = node("laptop");
        fs::create_dir_all(laptop.home().join("race_f")).unwrap();
        fs::create_dir_all(laptop.home().join("race_d")).unwrap();
        let f_path = laptop.home().join("race_f/item.bin");
        let d_path = laptop.home().join("race_d/item.bin");
        fs::write(&f_path, payload).unwrap();
        fs::write(&d_path, payload).unwrap();

        let (out_a, out_b, a_was_done) = std::thread::scope(|scope| {
            let h_a = scope.spawn(|| {
                run_transfer_env(
                    &laptop,
                    json!({"from": "~/race_f/item.bin", "to": "~/race_d/item.bin", "move": true}),
                    &[
                        ("LEGION_TEST_MOVE_LOCK_LEASE_MS", "1500"),
                        ("LEGION_TEST_DELETE_HASH_DELAY_MS", "4500"),
                    ],
                )
            });
            // Wait until A has actually acquired its move locks, then past one full lease, so A is
            // guaranteed mid-hash past the initial one while still leaving ~3 s of margin for move B to
            // spawn and collide even on a loaded CI runner.
            let lock_dir = laptop.state().join("xfer/move-lock");
            let wait_lock = Instant::now() + PATIENCE;
            while !fs::read_dir(&lock_dir)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("lock"))
            {
                assert!(
                    Instant::now() < wait_lock,
                    "move A never acquired move lock"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(1600));
            let b_res = run_transfer_env(
                &laptop,
                json!({"from": "~/race_d/item.bin", "to": "~/race_f/item.bin", "move": true}),
                &[("LEGION_TEST_MOVE_LOCK_LEASE_MS", "1500")],
            );
            let a_was_done = h_a.is_finished();
            (h_a.join().unwrap(), b_res, a_was_done)
        });
        assert!(
            [&f_path, &d_path]
                .iter()
                .any(|path| fs::read(path).is_ok_and(|left| left == payload)),
            "both copies are gone:\n{}\n{}",
            out_a.stdout,
            out_b.stdout
        );
        // On a slow machine B may come when A is through, or A may miss a renewal.
        let b_came_late = a_was_done && out_b.code == 0;
        if (b_came_late || lost_its_lock(&out_a)) && Instant::now() < deadline {
            continue;
        }
        break (laptop, f_path, d_path, out_a, out_b);
    };
    let a_ok = ok(&out_a);
    assert_eq!(a_ok["source_removed"], 1, "{a_ok}");
    let b_err = refused(&out_b);
    assert_eq!(
        b_err["code"], "conflict",
        "move B must see conflict while A holds pinned lock: {b_err}"
    );
    assert!(!f_path.exists(), "A removed F cleanly");
    assert_eq!(
        fs::read(&d_path).unwrap(),
        payload,
        "D MUST survive with full payload!"
    );

    // 2. Holder stops renewing mid-move; lock expires and sends `{"status":"lost"}`, and a
    //    subsequent `delete` carrying that expired `lock_id` is refused with `conflict` and
    //    removes NOTHING.
    let target2 = laptop.home().join("keep_after_lost_lock.bin");
    fs::write(&target2, b"keep-me-intact").unwrap();
    let mut lock_child = Command::new(LEGION_BIN)
        .arg("stream")
        .env("LEGION_HOME", legion_home_of(&laptop))
        .env("HOME", laptop.home())
        .env("USERPROFILE", laptop.home())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lock_in = lock_child.stdin.take().unwrap();
    let mut lock_out = BufReader::new(lock_child.stdout.take().unwrap());
    writeln!(
        lock_in,
        "{}",
        json!({
            "protocol": 1,
            "op": "lock",
            "paths": ["~/keep_after_lost_lock.bin"],
            "lease_ms": 150,
        })
    )
    .unwrap();
    lock_in.flush().unwrap();
    let mut line = String::new();
    lock_out.read_line(&mut line).unwrap(); // greeting
    line.clear();
    lock_out.read_line(&mut line).unwrap(); // LockReady
    let ready: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ready["locked"], true, "{ready}");
    let expired_lock_id = ready["lock_id"].as_str().unwrap().to_owned();
    // Keep stdin open without renewing; the server MUST expire the lease and emit `{"status":"lost"}`.
    line.clear();
    lock_out.read_line(&mut line).unwrap();
    let lost_msg: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lost_msg["status"], "lost", "{lost_msg}");
    drop(lock_in);
    let _ = lock_child.wait();

    let expired_del = stream_request_raw(
        &laptop,
        json!({
            "op": "delete",
            "root": "~/keep_after_lost_lock.bin",
            "names": [],
            "remove_root": true,
            "lock_id": expired_lock_id,
        }),
    );
    assert_eq!(
        expired_del["error"]["code"], "conflict",
        "delete with expired lock_id must return conflict: {expired_del}"
    );
    assert_eq!(
        fs::read(&target2).unwrap(),
        b"keep-me-intact",
        "expired lock_id must remove nothing"
    );

    // 3. Multi-file batch whose deletion takes several lease durations completes cleanly (proving
    //    background renewal + pinning + no max hold expiry).
    let deadline = Instant::now() + PATIENCE;
    let mut attempt = 0;
    let (batch_src, batch_dst, batch_run) = loop {
        attempt += 1;
        let (from, to) = (format!("batch_src{attempt}"), format!("batch_dst{attempt}"));
        let batch_src = laptop.home().join(&from);
        fs::create_dir_all(&batch_src).unwrap();
        for i in 0..5 {
            fs::write(batch_src.join(format!("f{i}.txt")), format!("batch-{i}")).unwrap();
        }
        let run = run_transfer_env(
            &laptop,
            json!({"from": format!("~/{from}"), "to": format!("~/{to}"), "move": true}),
            &[
                ("LEGION_TEST_MOVE_LOCK_LEASE_MS", "1000"),
                ("LEGION_TEST_DELETE_HASH_DELAY_MS", "500"),
            ],
        );
        // A slow machine may miss a renewal; a move that makes none loses its lock every time.
        if !lost_its_lock(&run) || Instant::now() >= deadline {
            break (batch_src, laptop.home().join(to), run);
        }
    };
    let batch_out = ok(&batch_run);
    assert_eq!(batch_out["files_sent"], 5, "{batch_out}");
    assert_eq!(batch_out["source_removed"], 6, "{batch_out}"); // 5 files + empty root dir
    assert!(!batch_src.exists());
    for i in 0..5 {
        assert_eq!(
            fs::read_to_string(batch_dst.join(format!("f{i}.txt"))).unwrap(),
            format!("batch-{i}")
        );
    }

    // 4. SIGSTOP of the mover after acquiring locks for longer than the lease, followed by
    //    SIGCONT: the move MUST end with `conflict` and source kept, never removing both copies.
    #[cfg(unix)]
    {
        let src_node = node("pi");
        let dst_node = node("box");
        let lock_marker = laptop.home().join("sigstop.locked");
        let paused_marker = laptop.home().join("sigstop.paused");
        let resume_marker = laptop.home().join("sigstop.resume");
        fleet(
            &laptop,
            &[
                ("pi", &src_node, "node", vec![]),
                (
                    "box",
                    &dst_node,
                    "pause-after-lock",
                    vec![
                        lock_marker.to_string_lossy().into_owned(),
                        paused_marker.to_string_lossy().into_owned(),
                        resume_marker.to_string_lossy().into_owned(),
                    ],
                ),
            ],
        );
        let sig_body = b"sigstop-must-keep-source";
        fs::write(src_node.home().join("stop.bin"), sig_body).unwrap();
        // Pre-seed destination with the exact same bytes so `verify_candidate_under_locks` issues a
        // `stat(checksum: true)` to `box` right after locks are acquired (triggering `paused_marker`).
        fs::write(dst_node.home().join("stop.bin"), sig_body).unwrap();

        let args_text =
            json!({"from": "pi:~/stop.bin", "to": "box:~/stop.bin", "move": true}).to_string();
        let child = Command::new(LEGION_BIN)
            .args(["fs.transfer", "--args", &args_text, "--json"])
            .env("LEGION_HOME", legion_home_of(&laptop))
            .env("HOME", laptop.home())
            .env("USERPROFILE", laptop.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env("LEGION_TEST_MOVE_LOCK_LEASE_MS", "1000")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().to_string();

        // Wait until both locks are acquired and `box` is paused inside `stat` (before `delete`).
        let deadline = Instant::now() + PATIENCE;
        while !paused_marker.exists() {
            assert!(
                Instant::now() < deadline,
                "mover never reached pause-after-lock point"
            );
            std::thread::sleep(Duration::from_millis(15));
        }

        // Freeze the mover process with SIGSTOP, then release `box`'s helper gate so only SIGSTOP
        // holds the mover back while `pi`'s and `box`'s locks expire on their own.
        assert!(
            Command::new("kill")
                .args(["-STOP", &pid])
                .status()
                .unwrap()
                .success()
        );
        fs::write(&resume_marker, b"go").unwrap();

        // Wait until `pi`'s move-lock directory is completely empty (proving the lock genuinely
        // expired while the mover was stopped!).
        let pi_lock_dir = src_node.state().join("xfer/move-lock");
        let exp_deadline = Instant::now() + Duration::from_secs(10);
        while fs::read_dir(&pi_lock_dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("lock"))
        {
            assert!(
                Instant::now() < exp_deadline,
                "pi's move lock did not expire while mover was SIGSTOP'd"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Resume the mover with SIGCONT; it MUST detect the lost lock and keep the source!
        assert!(
            Command::new("kill")
                .args(["-CONT", &pid])
                .status()
                .unwrap()
                .success()
        );
        let out = child.wait_with_output().unwrap();
        let output = Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        let err = refused(&output);
        assert_eq!(
            err["code"], "conflict",
            "SIGSTOP past lease followed by SIGCONT must fail with conflict: {err}"
        );
        assert!(
            err["message"]
                .as_str()
                .unwrap_or("")
                .contains("source was kept"),
            "{err}"
        );
        assert_eq!(
            fs::read(src_node.home().join("stop.bin")).unwrap(),
            sig_body,
            "source MUST be kept after SIGSTOP past lease"
        );
        assert_eq!(
            fs::read(dst_node.home().join("stop.bin")).unwrap(),
            sig_body,
            "destination MUST remain intact"
        );
    }
}

/// Makes these transfers at once through one node, which fails if they come to wait for each other.
fn transfer_all_at_once(from: &Home, transfers: Vec<(String, String)>) {
    let calls = transfers
        .into_iter()
        .map(|(from, to)| ("fs.transfer", json!({"from": from, "to": to})))
        .collect();
    let mut caller = from.caller();
    for run in caller.call_all(calls) {
        ok(&run);
    }
    assert_eq!(caller.finish(), 0);
}

/// Each transfer holds a stream open to read from `pi` while it needs another one to write there.
/// 64 at once is far beyond any number of streams a machine was ever limited to.
fn many_transfers_within_one_machine_at_once_never_deadlock() {
    let laptop = node("laptop");
    let pi = node("pi");
    fleet(&laptop, &[("pi", &pi, "node", vec![])]);
    let src = pi.home().join("src");
    fs::create_dir_all(&src).unwrap();
    for i in 0..64 {
        fs::write(src.join(format!("f{i}.bin")), format!("payload-{i}")).unwrap();
    }
    transfer_all_at_once(
        &laptop,
        (0..64)
            .map(|i| (format!("pi:~/src/f{i}.bin"), format!("pi:~/dst/f{i}.bin")))
            .collect(),
    );
    for i in 0..64 {
        assert_eq!(
            fs::read_to_string(pi.home().join(format!("dst/f{i}.bin"))).unwrap(),
            format!("payload-{i}")
        );
    }
}

/// Eight transfers each way between two machines, where each could hold what the other waits for.
fn transfers_that_cross_between_two_machines_never_deadlock() {
    let laptop = node("laptop");
    let pi = node("pi");
    let nas = node("nas");
    fleet(
        &laptop,
        &[("pi", &pi, "node", vec![]), ("nas", &nas, "node", vec![])],
    );
    let ways = [("pi", &pi, "nas", &nas), ("nas", &nas, "pi", &pi)];
    let mut crossed = Vec::new();
    for (source, home, target, _) in ways {
        fs::create_dir_all(home.home().join("out")).unwrap();
        for i in 0..8 {
            let name = format!("{source}{i}.bin");
            fs::write(
                home.home().join("out").join(&name),
                format!("{source}-to-{target}-{i}"),
            )
            .unwrap();
            crossed.push((
                format!("{source}:~/out/{name}"),
                format!("{target}:~/in/{name}"),
            ));
        }
    }
    // One from each side in turn, so that both are under way from the start.
    let (from_pi, from_nas) = crossed.split_at(8);
    transfer_all_at_once(
        &laptop,
        from_pi
            .iter()
            .zip(from_nas)
            .flat_map(|(a, b)| [a.clone(), b.clone()])
            .collect(),
    );
    for (source, _, target, home) in ways {
        for i in 0..8 {
            assert_eq!(
                fs::read_to_string(home.home().join(format!("in/{source}{i}.bin"))).unwrap(),
                format!("{source}-to-{target}-{i}")
            );
        }
    }
}
