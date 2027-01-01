//! End-to-end tests for first-run setup (`meta.init` / `legion init`), AI agent registration
//! (`agent.*` / `legion agents`), multi-node configuration sync (`fleet.sync` / `config.*`), and
//! the new `meta.doctor` checks through real `legion` processes with isolated `LEGION_HOME`s.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use common::Home;
use serde_json::{Value, json};

const LEGION_BIN: &str = env!("CARGO_BIN_EXE_legion");
const HELPER_FLAG: &str = "--setup-helper";

type Test = (&'static str, fn());

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(HELPER_FLAG) {
        return run_helper(&args[1..]);
    }

    let tests: &[Test] = &[
        (
            "meta_init_empty_idempotent_and_generated_roles",
            meta_init_empty_idempotent_and_generated_roles,
        ),
        (
            "agent_add_list_remove_against_fake_program_on_path",
            agent_add_list_remove_against_fake_program_on_path,
        ),
        (
            "fleet_sync_status_push_pull_conflicts_force_validation_backups_tools_d_and_permissions",
            fleet_sync_status_push_pull_conflicts_force_validation_backups_tools_d_and_permissions,
        ),
        (
            "meta_doctor_fleet_reachability_quick_and_policy_warning",
            meta_doctor_fleet_reachability_quick_and_policy_warning,
        ),
        (
            "secret_locations_refused_and_skipped_in_recursive_tools",
            secret_locations_refused_and_skipped_in_recursive_tools,
        ),
        (
            "fleet_sync_ext_define_dotted_filename_runs_on_peer",
            fleet_sync_ext_define_dotted_filename_runs_on_peer,
        ),
        (
            "config_write_and_sync_validate_tools_d_strictly",
            config_write_and_sync_validate_tools_d_strictly,
        ),
        (
            "a_misspelt_policy_rule_is_refused_when_written_and_said_when_synced",
            a_misspelt_policy_rule_is_refused_when_written_and_said_when_synced,
        ),
        (
            "fleet_sync_expect_absent_race_directional_status_and_only_one_side",
            fleet_sync_expect_absent_race_directional_status_and_only_one_side,
        ),
        (
            "non_admin_cannot_create_or_link_secret_ancestors_in_any_tool",
            non_admin_cannot_create_or_link_secret_ancestors_in_any_tool,
        ),
        (
            "meta_update_from_local_binary_replaces_temp_copy_and_keeps_prev",
            meta_update_from_local_binary_replaces_temp_copy_and_keeps_prev,
        ),
    ];
    legion_testkit::main(tests, |test| test())
}

fn run_helper(args: &[String]) -> ExitCode {
    let Some((mode, rest)) = args.split_first() else {
        eprintln!("missing helper mode");
        return ExitCode::from(2);
    };
    match mode.as_str() {
        // run <legion_bin> <legion_home> <user_home>
        "run" => {
            let status = Command::new(&rest[0])
                .arg("rpc")
                .env("LEGION_HOME", &rest[1])
                .env("HOME", &rest[2])
                .env("USERPROFILE", &rest[2])
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .unwrap();
            exit_from_status(status)
        }
        // race-create <legion_bin> <legion_home> <user_home> <file_to_create> <content>
        // Proxies `legion rpc` and creates <file_to_create> right before forwarding `config.write`,
        // simulating a concurrent file creation after `config.read` reported it absent.
        "race-create" => {
            let mut child = Command::new(&rest[0])
                .arg("rpc")
                .env("LEGION_HOME", &rest[1])
                .env("HOME", &rest[2])
                .env("USERPROFILE", &rest[2])
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let mut child_in = child.stdin.take().unwrap();
            let mut child_out = child.stdout.take().unwrap();
            let out_pump = std::thread::spawn(move || {
                let mut stdout = io::stdout().lock();
                let _ = io::copy(&mut child_out, &mut stdout);
                let _ = stdout.flush();
            });
            let race_path = PathBuf::from(&rest[3]);
            let race_content = rest[4].clone();
            let mut created = false;
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                if !created && line.contains("\"config.write\"") {
                    if let Some(parent) = race_path.parent() {
                        fs::create_dir_all(parent).unwrap();
                    }
                    fs::write(&race_path, &race_content).unwrap();
                    created = true;
                }
                if child_in.write_all(line.as_bytes()).is_err() || child_in.flush().is_err() {
                    break;
                }
                line.clear();
            }
            drop(child_in);
            let _ = out_pump.join();
            let status = child.wait().unwrap();
            exit_from_status(status)
        }
        // fail: simulates an unreachable machine immediately.
        "fail" => {
            eprintln!("connection refused");
            ExitCode::from(1)
        }
        // wrong-protocol: answers hello claiming an unsupported protocol version.
        "wrong-protocol" => {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            println!(
                "{}",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "node": "oldbox",
                        "version": "0.0.1",
                        "protocol": 99,
                        "os": "linux",
                        "arch": "x86_64",
                        "systems": []
                    }
                })
            );
            ExitCode::SUCCESS
        }
        // bad-hello: answers hello with a malformed result object.
        "bad-hello" => {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            println!(
                "{}",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"unexpected": true}
                })
            );
            ExitCode::SUCCESS
        }
        // fake-claude <state_file> <log_file> <argv...>
        "fake-claude" => {
            let state_file = Path::new(&rest[0]);
            let log_file = Path::new(&rest[1]);
            let forwarded = &rest[2..];

            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_file)
                .unwrap();
            writeln!(file, "{}", serde_json::to_string(forwarded).unwrap()).unwrap();

            match forwarded {
                [mcp, list] if mcp == "mcp" && list == "list" => {
                    if state_file.exists() {
                        println!(
                            "Checking MCP server health...\nlegion: /fake/legion mcp --as agent:claude --compact - ✓ Connected"
                        );
                    } else {
                        println!(
                            "No MCP servers configured. Use `claude mcp add` to add a server."
                        );
                    }
                    ExitCode::SUCCESS
                }
                [mcp, add, ..] if mcp == "mcp" && add == "add" => {
                    fs::write(state_file, b"registered").unwrap();
                    println!("Added stdio MCP server legion");
                    ExitCode::SUCCESS
                }
                [mcp, remove, ..] if mcp == "mcp" && remove == "remove" => {
                    let _ = fs::remove_file(state_file);
                    println!("Removed MCP server legion");
                    ExitCode::SUCCESS
                }
                _ => {
                    eprintln!("unexpected fake-claude args: {forwarded:?}");
                    ExitCode::from(1)
                }
            }
        }
        other => {
            eprintln!("unknown helper mode: {other}");
            ExitCode::from(2)
        }
    }
}

fn exit_from_status(status: std::process::ExitStatus) -> ExitCode {
    let code = status.code().unwrap_or(1);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn self_exe() -> String {
    std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn run_argv(home: &Home) -> Vec<String> {
    vec![
        self_exe(),
        HELPER_FLAG.to_owned(),
        "run".to_owned(),
        LEGION_BIN.to_owned(),
        home.state()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        home.home().to_string_lossy().into_owned(),
    ]
}

fn fail_argv() -> Vec<String> {
    vec![self_exe(), HELPER_FLAG.to_owned(), "fail".to_owned()]
}

fn toml_argv(argv: &[String]) -> String {
    serde_json::to_string(argv).unwrap()
}

fn config_dir(home: &Home) -> PathBuf {
    home.state().parent().unwrap().join("config")
}

fn meta_init_empty_idempotent_and_generated_roles() {
    let home = Home::new();

    // Dry run reports what would be created without writing anything.
    let dry = home.run(&["init", "--name", "tower", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    let dry_json = dry.json();
    assert_eq!(dry_json["node"], json!("tower"));
    assert_eq!(dry_json["created"].as_array().unwrap().len(), 2);
    assert!(dry_json["kept"].as_array().unwrap().is_empty());
    assert!(!config_dir(&home).join("node.toml").exists());
    assert!(!config_dir(&home).join("policy.toml").exists());

    // First real run creates both node.toml and policy.toml.
    let first = home.run(&["init", "--name", "tower"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    let first_json = first.json();
    assert_eq!(first_json["node"], json!("tower"));
    assert_eq!(first_json["created"].as_array().unwrap().len(), 2);
    assert!(first_json["kept"].as_array().unwrap().is_empty());
    let next: Vec<String> = first_json["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let joined_next = next.join("\n");
    assert!(joined_next.contains("fleet.discover"), "{joined_next}");
    assert!(joined_next.contains("agents add"), "{joined_next}");
    assert!(joined_next.contains("meta.doctor"), "{joined_next}");

    // Verify node.toml contents include commented busy = "none" and section examples.
    let node_text = fs::read_to_string(config_dir(&home).join("node.toml")).unwrap();
    assert!(node_text.contains("name = \"tower\""), "{node_text}");
    assert!(node_text.contains("# busy = \"none\""), "{node_text}");
    assert!(node_text.contains("# [svc]"), "{node_text}");
    assert!(node_text.contains("# [power]"), "{node_text}");
    assert!(node_text.contains("# [serve]"), "{node_text}");

    // Customise node.toml and re-run init: nothing changes byte for byte.
    let custom_node = format!("{node_text}\n# custom note kept verbatim\n");
    fs::write(config_dir(&home).join("node.toml"), &custom_node).unwrap();
    let policy_bytes = fs::read(config_dir(&home).join("policy.toml")).unwrap();

    let second = home.run(&["meta.init"]);
    assert_eq!(second.code, 0, "{}", second.stderr);
    let second_json = second.json();
    assert!(second_json["created"].as_array().unwrap().is_empty());
    assert_eq!(second_json["kept"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(config_dir(&home).join("node.toml")).unwrap(),
        custom_node
    );
    assert_eq!(
        fs::read(config_dir(&home).join("policy.toml")).unwrap(),
        policy_bytes
    );

    // Append principals referencing the three generated roles and verify real enforcement.
    let mut policy_with_principals = String::from_utf8(policy_bytes).unwrap();
    assert!(!policy_with_principals.contains("[roles.maintainer]"));
    policy_with_principals.push_str(
        "\n[principals.viewer]\nrole = \"observer\"\n\
         [principals.writer]\nrole = \"editor\"\n\
         [principals.ops]\nrole = \"operator\"\n",
    );
    home.write_config("policy.toml", &policy_with_principals);

    let mut home_rpc = home.caller();
    // Observer: can read inside ~/projects, denied outside ~/projects, cannot write or read audit.
    assert_eq!(home_rpc.run(&["meta.version", "--as", "viewer"]).code, 0);
    assert_eq!(
        home_rpc
            .run(&["fs.list", "path=~/projects", "--as", "viewer"])
            .code,
        0
    );
    let viewer_outside = home_rpc.run(&["fs.list", "path=~/.ssh", "--as", "viewer"]);
    assert_eq!(viewer_outside.code, 1);
    assert_eq!(viewer_outside.json()["code"], json!("denied"));
    let viewer_audit = home_rpc.run(&["audit.tail", "--as", "viewer"]);
    assert_eq!(viewer_audit.code, 1);
    assert_eq!(viewer_audit.json()["code"], json!("denied"));
    let viewer_write = home_rpc.run(&[
        "fs.write",
        "path=~/projects/app/nope.txt",
        "content=x",
        "--as",
        "viewer",
    ]);
    assert_eq!(viewer_write.code, 1);
    assert_eq!(viewer_write.json()["code"], json!("denied"));

    // Editor: can write under ~/projects, denied outside ~/projects, denied exec/destroy/admin.
    let ed_write = home_rpc.run(&[
        "fs.write",
        "path=~/projects/app/hello.txt",
        "content=hi",
        "--as",
        "writer",
    ]);
    assert_eq!(ed_write.code, 0, "{}", ed_write.stdout);
    let ed_outside = home_rpc.run(&["fs.list", "path=~/.ssh", "--as", "writer"]);
    assert_eq!(ed_outside.code, 1);
    assert_eq!(ed_outside.json()["code"], json!("denied"));
    let ed_exec = home_rpc.run(&["exec.run", "cmd=echo hi", "--as", "writer"]);
    assert_eq!(ed_exec.code, 1);
    assert_eq!(ed_exec.json()["code"], json!("denied"));
    let ed_proj_add = home_rpc.run(&[
        "proj.add",
        "name=x",
        "path=~/projects/app",
        "--as",
        "writer",
    ]);
    assert_eq!(ed_proj_add.code, 1);
    assert_eq!(ed_proj_add.json()["code"], json!("denied"));
    let ed_xfer = home_rpc.run(&[
        "fs.transfer",
        "from=~/projects/app/hello.txt",
        "to=~/projects/app/hello2.txt",
        "--as",
        "writer",
    ]);
    assert_eq!(ed_xfer.code, 1);
    assert_eq!(ed_xfer.json()["code"], json!("denied"));
    let ed_audit = home_rpc.run(&["audit.tail", "--as", "writer"]);
    assert_eq!(ed_audit.code, 1);
    assert_eq!(ed_audit.json()["code"], json!("denied"));
    let ed_admin = home_rpc.run(&["token.list", "--as", "writer"]);
    assert_eq!(ed_admin.code, 1);
    assert_eq!(ed_admin.json()["code"], json!("denied"));

    // Operator: can write, destroy, and read audit, but cannot administer or run power tools.
    let op_remove = home_rpc.run(&["fs.remove", "path=~/projects/app/hello.txt", "--as", "ops"]);
    assert_eq!(op_remove.code, 0, "{}", op_remove.stdout);
    assert_eq!(home_rpc.run(&["audit.tail", "--as", "ops"]).code, 0);
    let op_admin = home_rpc.run(&["token.list", "--as", "ops"]);
    assert_eq!(op_admin.code, 1);
    assert_eq!(op_admin.json()["code"], json!("denied"));
    let op_init = home_rpc.run(&["meta.init", "--as", "ops"]);
    assert_eq!(op_init.code, 1);
    assert_eq!(op_init.json()["code"], json!("denied"));
}

fn agent_add_list_remove_against_fake_program_on_path() {
    let home = Home::new();
    let fake_dir = tempfile::tempdir().unwrap();
    let tools_dir = fake_dir.path().join("fake_tools");
    fs::create_dir_all(&tools_dir).unwrap();
    let state_file = fake_dir.path().join("claude.state");
    let log_file = fake_dir.path().join("claude.log");

    install_fake_claude(&tools_dir, &state_file, &log_file);

    let run_with_fake_path = |args: &[&str]| {
        let output = home
            .command(args)
            .env("PATH", &tools_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        common::Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    };

    // Registering as owner without --allow-owner is denied.
    let owner_denied = run_with_fake_path(&["agents", "add", "claude", "--as", "owner"]);
    assert_eq!(owner_denied.code, 1);
    assert_eq!(owner_denied.json()["code"], json!("denied"));

    // Unknown principal in policy.toml is refused with not_found.
    let missing_principal =
        run_with_fake_path(&["agents", "add", "claude", "--as", "agent:claude"]);
    assert_eq!(missing_principal.code, 1);
    assert_eq!(missing_principal.json()["code"], json!("not_found"));

    // Add principal to policy.toml.
    home.write_config(
        "policy.toml",
        "default = \"owner\"\n\n[roles.operator]\nallow = [\"effect:read\", \"effect:write\"]\npaths = [\"~/projects/**\"]\n\n[principals.\"agent:claude\"]\nrole = \"operator\"\n",
    );

    // dry_run returns the exact command without invoking the fake program.
    let dry = run_with_fake_path(&[
        "agents",
        "add",
        "claude",
        "--as",
        "agent:claude",
        "--dry-run",
    ]);
    assert_eq!(dry.code, 0, "{}", dry.stdout);
    let dry_json = dry.json();
    assert_eq!(dry_json["registered"], json!(false));
    assert!(!log_file.exists());
    let cmd = dry_json["command"].as_array().unwrap();
    assert_eq!(cmd[0], json!("claude"));
    assert_eq!(cmd[1], json!("mcp"));
    assert_eq!(cmd[2], json!("add"));
    assert_eq!(cmd[3], json!("-s"));
    assert_eq!(cmd[4], json!("user"));
    assert_eq!(cmd[5], json!("legion"));
    assert_eq!(cmd[6], json!("--"));
    assert!(Path::new(cmd[7].as_str().unwrap()).is_absolute());
    assert_eq!(cmd[8], json!("mcp"));
    assert_eq!(cmd[9], json!("--as"));
    assert_eq!(cmd[10], json!("agent:claude"));
    assert_eq!(cmd[11], json!("--compact"));

    // Real add runs the fake claude binary and records its exact argv.
    let added = run_with_fake_path(&["agents", "add", "claude", "--as", "agent:claude"]);
    assert_eq!(added.code, 0, "{}", added.stdout);
    assert_eq!(added.json()["registered"], json!(true));

    let calls: Vec<Vec<String>> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let add_call = calls
        .iter()
        .find(|argv| argv.get(1).map(String::as_str) == Some("add"))
        .expect("fake claude should have received `mcp add`");
    assert_eq!(
        &add_call[..6],
        &["mcp", "add", "-s", "user", "legion", "--"]
    );
    assert_eq!(
        &add_call[7..],
        &["mcp", "--as", "agent:claude", "--compact"]
    );

    // agent.list reports claude installed & registered = yes, others not installed & unknown.
    let listed = run_with_fake_path(&["agents", "list"]);
    assert_eq!(listed.code, 0, "{}", listed.stdout);
    let agents = listed.json()["agents"].as_array().unwrap().clone();
    let claude = agents
        .iter()
        .find(|a| a["agent"] == json!("claude"))
        .unwrap();
    assert_eq!(claude["installed"], json!(true));
    assert_eq!(claude["registered"], json!("yes"));
    let codex = agents
        .iter()
        .find(|a| a["agent"] == json!("codex"))
        .unwrap();
    assert_eq!(codex["installed"], json!(false));
    assert_eq!(codex["registered"], json!("unknown"));

    // Uninstalled agent returns unsupported with a hint.
    let missing_prog = run_with_fake_path(&["agents", "add", "codex", "--as", "agent:claude"]);
    assert_eq!(missing_prog.code, 1);
    assert_eq!(missing_prog.json()["code"], json!("unsupported"));
    assert!(missing_prog.json()["hint"].is_string());

    // OpenCode remove returns unsupported cleanly.
    let oc_rm = run_with_fake_path(&["agents", "remove", "opencode", "--dry-run"]);
    assert_eq!(oc_rm.code, 1);
    assert_eq!(oc_rm.json()["code"], json!("unsupported"));

    // Remove claude via fake program, then list confirms registered = no.
    let removed = run_with_fake_path(&["agents", "remove", "claude"]);
    assert_eq!(removed.code, 0, "{}", removed.stdout);
    assert_eq!(removed.json()["removed"], json!(true));

    let after = run_with_fake_path(&["agents", "list"]);
    let after_claude = after.json()["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["agent"] == json!("claude"))
        .unwrap()
        .clone();
    assert_eq!(after_claude["registered"], json!("no"));
}

fn install_fake_claude(dir: &Path, state_file: &Path, log_file: &Path) {
    let exe = self_exe();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script_path = dir.join("claude");
        let script = format!(
            "#!/bin/sh\nexec '{}' '{}' fake-claude '{}' '{}' \"$@\"\n",
            exe.replace('\'', "'\\''"),
            HELPER_FLAG,
            state_file.display().to_string().replace('\'', "'\\''"),
            log_file.display().to_string().replace('\'', "'\\''"),
        );
        fs::write(&script_path, script).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    {
        let script_path = dir.join("claude.cmd");
        let script = format!(
            "@echo off\r\n\"{}\" {} fake-claude \"{}\" \"{}\" %*\r\n",
            exe,
            HELPER_FLAG,
            state_file.display(),
            log_file.display(),
        );
        fs::write(&script_path, script).unwrap();
    }
}

fn fleet_sync_status_push_pull_conflicts_force_validation_backups_tools_d_and_permissions() {
    let laptop = Home::new();
    let pi = Home::new();

    laptop.write_config("node.toml", "name = \"laptop\"\n");
    pi.write_config("node.toml", "name = \"pi\"\n");

    let fleet_toml = format!("[machines.pi]\ncommand = {}\n", toml_argv(&run_argv(&pi)));
    laptop.write_config("fleet.toml", &fleet_toml);

    let policy_v1 = "\
default = \"owner\"

[roles.operator]
allow = [\"effect:read\", \"effect:write\", \"effect:exec\", \"effect:destroy\"]
deny = [\"effect:power\", \"effect:admin\"]

[principals.ops]
role = \"operator\"

[principals.semi]
role = \"owner\"
";
    let projects_v1 = "[projects.demo.on]\nlaptop = \"~/projects/demo\"\n";
    let tool_v1 = "name = \"demo.hello\"\ndescription = \"Say hello.\"\neffect = \"read\"\ncmd = \"echo hello\"\n";

    laptop.write_config("policy.toml", policy_v1);
    laptop.write_config("projects.toml", projects_v1);
    fs::create_dir_all(config_dir(&laptop).join("tools.d")).unwrap();
    fs::write(
        config_dir(&laptop).join("tools.d").join("demo.hello.toml"),
        tool_v1,
    )
    .unwrap();

    let mut laptop_rpc = laptop.caller();
    // 1. Disallowed document names are refused locally and remotely.
    for bad in [
        "node.toml",
        "tokens.toml",
        "tools.d/../node.toml",
        "other.toml",
    ] {
        let sync_bad = laptop_rpc.run(&["fleet.sync", &format!("documents=[\"{bad}\"]")]);
        assert_eq!(sync_bad.code, 1, "{bad}");
        assert_eq!(sync_bad.json()["code"], json!("invalid_args"), "{bad}");

        let read_bad = laptop_rpc.run(&["config.read", &format!("document={bad}")]);
        assert_eq!(read_bad.code, 1, "{bad}");
        assert_eq!(read_bad.json()["code"], json!("invalid_args"), "{bad}");

        let write_bad = laptop_rpc.run(&[
            "config.write",
            &format!("document={bad}"),
            "content=name = \"x\"\n",
        ]);
        assert_eq!(write_bad.code, 1, "{bad}");
        assert_eq!(write_bad.json()["code"], json!("invalid_args"), "{bad}");
    }

    // 2. Non-admin role is denied on the local end.
    let local_denied = laptop_rpc.run(&["fleet.sync", "--as", "ops"]);
    assert_eq!(local_denied.code, 1);
    assert_eq!(local_denied.json()["code"], json!("denied"));

    // 3. Initial status shows only_here without writing anything to pi or sidecars.
    let status = laptop_rpc.run(&[
        "fleet.sync",
        "documents=[\"policy.toml\",\"projects.toml\",\"tools.d/demo.hello.toml\"]",
    ]);
    assert_eq!(status.code, 0, "{}", status.stdout);
    let pi_status = &status.json()["results"]["pi"];
    assert_eq!(pi_status["policy.toml"]["status"], json!("only_here"));
    assert_eq!(pi_status["projects.toml"]["status"], json!("only_here"));
    assert_eq!(
        pi_status["tools.d/demo.hello.toml"]["status"],
        json!("only_here")
    );
    assert!(!config_dir(&pi).join("policy.toml").exists());

    // 4. Push sends all three documents to pi, records sidecars on laptop, and audits before/after hashes on pi.
    let pushed = laptop.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"policy.toml\",\"projects.toml\",\"tools.d/demo.hello.toml\"]",
    ]);
    assert_eq!(pushed.code, 0, "{}", pushed.stdout);
    let pi_pushed = &pushed.json()["results"]["pi"];
    assert_eq!(pi_pushed["policy.toml"]["status"], json!("pushed"));
    assert_eq!(pi_pushed["projects.toml"]["status"], json!("pushed"));
    assert_eq!(
        pi_pushed["tools.d/demo.hello.toml"]["status"],
        json!("pushed")
    );

    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("policy.toml")).unwrap(),
        policy_v1
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("projects.toml")).unwrap(),
        projects_v1
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("tools.d").join("demo.hello.toml")).unwrap(),
        tool_v1
    );

    // Sidecar exists on laptop with per-peer hash.
    let sidecar_path = laptop
        .state()
        .join("sync")
        .join("sidecars")
        .join("policy.toml.json");
    let sidecar: Value = serde_json::from_str(&fs::read_to_string(&sidecar_path).unwrap()).unwrap();
    assert_eq!(sidecar["last_peer"], json!("pi"));
    assert!(
        sidecar["peers"]["pi"]["hash"]
            .as_str()
            .unwrap()
            .starts_with("blake3:")
    );

    // Audit log on pi records hash_before and hash_after for policy.toml.
    let pi_audit = pi.audit();
    assert!(
        pi_audit.iter().any(|entry| {
            entry["tool"] == json!("config.write.applied")
                && entry["args"]["document"] == json!("policy.toml")
                && entry["args"]["hash_before"].is_null()
                && entry["args"]["hash_after"]
                    .as_str()
                    .is_some_and(|h| h.starts_with("blake3:"))
        }),
        "{pi_audit:?}"
    );

    // 5. Status after push reports same.
    let status_same = laptop_rpc.run(&[
        "fleet.sync",
        "documents=[\"policy.toml\",\"projects.toml\",\"tools.d/demo.hello.toml\"]",
    ]);
    assert_eq!(
        status_same.json()["results"]["pi"]["projects.toml"]["status"],
        json!("same")
    );

    // 6. Clean fast-forward push creates a backup on pi.
    let projects_v2 =
        "[projects.demo.on]\nlaptop = \"~/projects/demo\"\npi = \"~/projects/demo\"\n";
    laptop.write_config("projects.toml", projects_v2);
    let push_v2 = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(push_v2.code, 0, "{}", push_v2.stdout);
    let v2_entry = &push_v2.json()["results"]["pi"]["projects.toml"];
    assert_eq!(v2_entry["status"], json!("pushed"));
    let backup_path = v2_entry["backup"].as_str().expect("backup path expected");
    assert_eq!(fs::read_to_string(backup_path).unwrap(), projects_v1);
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("projects.toml")).unwrap(),
        projects_v2
    );

    // 7. Remote changed since last sync -> conflict (nothing overwritten), then force=true overwrites.
    let projects_pi_edit = "[projects.pi_only.on]\npi = \"~/projects/pi_only\"\n";
    let projects_laptop_edit = "[projects.laptop_only.on]\nlaptop = \"~/projects/laptop_only\"\n";
    pi.write_config("projects.toml", projects_pi_edit);
    laptop.write_config("projects.toml", projects_laptop_edit);

    let conflict = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(conflict.code, 0, "{}", conflict.stdout);
    assert_eq!(
        conflict.json()["results"]["pi"]["projects.toml"]["status"],
        json!("conflict")
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("projects.toml")).unwrap(),
        projects_pi_edit
    );

    let forced = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"projects.toml\"]",
        "force=true",
    ]);
    assert_eq!(forced.code, 0, "{}", forced.stdout);
    assert_eq!(
        forced.json()["results"]["pi"]["projects.toml"]["status"],
        json!("pushed")
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("projects.toml")).unwrap(),
        projects_laptop_edit
    );
    assert_eq!(
        fs::read_to_string(
            pi.state()
                .join("sync")
                .join("backups")
                .join("projects.toml.bak")
        )
        .unwrap(),
        projects_pi_edit
    );

    // 8. Pull brings changes and new tools.d files back from pi, and detects local conflicts.
    let tool_v2 = "name = \"demo.hello\"\ndescription = \"Say hello from pi.\"\neffect = \"read\"\ncmd = \"echo pi\"\n";
    let tool_remote_only = "name = \"demo.ping\"\ndescription = \"Ping from pi.\"\neffect = \"read\"\ncmd = \"echo ping\"\n";
    fs::write(
        config_dir(&pi).join("tools.d").join("demo.hello.toml"),
        tool_v2,
    )
    .unwrap();
    fs::write(
        config_dir(&pi).join("tools.d").join("demo.ping.toml"),
        tool_remote_only,
    )
    .unwrap();

    let pulled = laptop_rpc.run(&["fleet.sync", "direction=pull", "from=pi"]);
    assert_eq!(pulled.code, 0, "{}", pulled.stdout);
    let pulled_pi = &pulled.json()["results"]["pi"];
    assert_eq!(
        pulled_pi["tools.d/demo.hello.toml"]["status"],
        json!("pulled")
    );
    assert_eq!(
        pulled_pi["tools.d/demo.ping.toml"]["status"],
        json!("pulled")
    );
    assert_eq!(
        fs::read_to_string(config_dir(&laptop).join("tools.d").join("demo.hello.toml")).unwrap(),
        tool_v2
    );
    assert_eq!(
        fs::read_to_string(config_dir(&laptop).join("tools.d").join("demo.ping.toml")).unwrap(),
        tool_remote_only
    );
    assert_eq!(
        fs::read_to_string(
            laptop
                .state()
                .join("sync")
                .join("backups")
                .join("tools.d")
                .join("demo.hello.toml.bak")
        )
        .unwrap(),
        tool_v1
    );

    // Divergent local edit causes pull conflict until force=true.
    fs::write(
        config_dir(&laptop).join("tools.d").join("demo.hello.toml"),
        "name = \"demo.hello\"\ndescription = \"Local edit.\"\neffect = \"read\"\ncmd = \"echo local\"\n",
    )
    .unwrap();
    fs::write(
        config_dir(&pi).join("tools.d").join("demo.hello.toml"),
        "name = \"demo.hello\"\ndescription = \"Remote edit.\"\neffect = \"read\"\ncmd = \"echo remote\"\n",
    )
    .unwrap();
    let pull_conflict = laptop_rpc.run(&[
        "fleet.sync",
        "direction=pull",
        "from=pi",
        "documents=[\"tools.d/demo.hello.toml\"]",
    ]);
    assert_eq!(
        pull_conflict.json()["results"]["pi"]["tools.d/demo.hello.toml"]["status"],
        json!("conflict")
    );

    // 9. Invalid policy refused by receiver with sender told why (existing policy kept).
    let invalid_policy = laptop_rpc.run(&[
        "config.write",
        "document=policy.toml",
        "content=default = 123\n",
        "--on",
        "pi",
    ]);
    assert_eq!(invalid_policy.code, 1);
    let err = invalid_policy.json();
    assert_eq!(err["code"], json!("failed"));
    assert!(
        err["message"].as_str().unwrap().contains("policy.toml")
            && err["message"].as_str().unwrap().contains("line 1"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("policy.toml")).unwrap(),
        policy_v1
    );

    // Also verify invalid projects.toml pushed through fleet.sync is refused by receiver and reported to sender.
    laptop.write_config("projects.toml", "[projects.bad]\nunknown_key = 1\n");
    let bad_push = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"projects.toml\"]",
        "force=true",
    ]);
    assert_eq!(bad_push.code, 0, "{}", bad_push.stdout);
    let bad_entry = &bad_push.json()["results"]["pi"]["projects.toml"];
    assert_eq!(bad_entry["status"], json!("error"));
    assert!(
        bad_entry["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown_key"),
        "{bad_entry}"
    );
    assert_eq!(
        fs::read_to_string(config_dir(&pi).join("projects.toml")).unwrap(),
        projects_laptop_edit
    );

    // 10. Non-admin role on the remote end is denied even when allowed on the local end.
    let pi_narrow_policy = "\
default = \"owner\"

[roles.operator]
allow = [\"effect:read\", \"effect:write\", \"effect:exec\", \"effect:destroy\"]
deny = [\"effect:power\", \"effect:admin\"]

[principals.semi]
role = \"operator\"
";
    pi.write_config("policy.toml", pi_narrow_policy);
    let remote_denied = laptop_rpc.run(&[
        "fleet.sync",
        "direction=status",
        "documents=[\"projects.toml\"]",
        "--as",
        "semi",
    ]);
    assert_eq!(remote_denied.code, 0, "{}", remote_denied.stdout);
    let semi_entry = &remote_denied.json()["results"]["pi"]["projects.toml"];
    assert_eq!(semi_entry["status"], json!("error"));
    assert_eq!(semi_entry["error"]["code"], json!("denied"));
}

fn meta_doctor_fleet_reachability_quick_and_policy_warning() {
    // What the check of the thumbnail sandbox says when its worker was ended before it answered.
    const SANDBOX_CUT_OFF: &str = "unavailable (decode worker sandbox probe)";
    let gave_up = |checks: &[Value], detail: &str| {
        checks
            .iter()
            .any(|c| c["detail"].as_str().is_some_and(|d| d.contains(detail)))
    };
    let laptop = Home::new();
    let pi = Home::new();

    laptop.run(&["init", "--name", "laptop"]);
    pi.write_config("node.toml", "name = \"pi\"\n");

    let fleet_toml = format!(
        "[machines.pi]\ncommand = {}\n\n[machines.ghost]\ncommand = {}\n",
        toml_argv(&run_argv(&pi)),
        toml_argv(&fail_argv()),
    );
    laptop.write_config("fleet.toml", &fleet_toml);

    // Full doctor pings fleet machines concurrently: an unreachable machine is a warning (leaving
    // the node healthy) and operator allowing exec is warned too.
    let full = laptop.doctor(&[], |checks| gave_up(checks, SANDBOX_CUT_OFF));
    assert_eq!(full.code, 0, "{}", full.stderr);
    let full_json = full.json();
    assert_eq!(full_json["ok"], json!(true), "{full_json}");
    let checks = full_json["checks"].as_array().unwrap();

    let pi_check = checks
        .iter()
        .find(|c| c["name"] == json!("fleet: pi"))
        .unwrap();
    assert_eq!(pi_check["ok"], json!(true), "{pi_check}");
    let ghost_check = checks
        .iter()
        .find(|c| c["name"] == json!("fleet: ghost"))
        .unwrap();
    assert_eq!(ghost_check["ok"], json!(true), "{ghost_check}");
    assert_eq!(ghost_check["warning"], json!(true), "{ghost_check}");
    let ghost_detail = ghost_check["detail"].as_str().unwrap();
    assert!(
        ghost_detail.contains("ghost") && ghost_detail.contains("off"),
        "{ghost_check}"
    );

    let policy_warn = checks
        .iter()
        .find(|c| c["name"] == json!("policy exec roles"))
        .unwrap();
    assert_eq!(policy_warn["ok"], json!(true), "{policy_warn}");
    assert_eq!(policy_warn["warning"], json!(true), "{policy_warn}");
    let detail = policy_warn["detail"].as_str().unwrap();
    assert!(detail.contains("operator"), "{policy_warn}");
    assert!(
        detail.contains("as strong as the account, admin included"),
        "{policy_warn}"
    );

    // A machine answering with a different protocol or an unparseable hello reply stays a failure.
    let self_bin = std::env::current_exe().unwrap();
    let helper_argv = |mode: &str| {
        vec![
            self_bin.display().to_string(),
            HELPER_FLAG.to_owned(),
            mode.to_owned(),
        ]
    };
    let bad_fleet_toml = format!(
        "[machines.oldbox]\ncommand = {}\n\n[machines.garbled]\ncommand = {}\n",
        toml_argv(&helper_argv("wrong-protocol")),
        toml_argv(&helper_argv("bad-hello")),
    );
    laptop.write_config("fleet.toml", &bad_fleet_toml);
    let bad_proto = laptop.doctor(&[], |checks| gave_up(checks, "did not answer"));
    assert_eq!(bad_proto.code, 0, "{}", bad_proto.stderr);
    let bad_json = bad_proto.json();
    assert_eq!(bad_json["ok"], json!(false), "{bad_json}");
    let bad_checks = bad_json["checks"].as_array().unwrap();
    let oldbox = bad_checks
        .iter()
        .find(|c| c["name"] == json!("fleet: oldbox"))
        .unwrap();
    assert_eq!(oldbox["ok"], json!(false), "{oldbox}");
    let garbled = bad_checks
        .iter()
        .find(|c| c["name"] == json!("fleet: garbled"))
        .unwrap();
    assert_eq!(garbled["ok"], json!(false), "{garbled}");

    // Restore original fleet.toml before testing quick=true.
    laptop.write_config("fleet.toml", &fleet_toml);

    // quick=true skips fleet reachability checks so the local node reports healthy.
    let quick = laptop.doctor(&["quick=true"], |checks| gave_up(checks, SANDBOX_CUT_OFF));
    assert_eq!(quick.code, 0, "{}", quick.stderr);
    let quick_json = quick.json();
    assert_eq!(quick_json["ok"], json!(true), "{quick_json}");
    let quick_checks = quick_json["checks"].as_array().unwrap();
    assert!(
        !quick_checks.iter().any(|c| c["name"]
            .as_str()
            .unwrap_or_default()
            .starts_with("fleet: ")),
        "{quick_checks:?}"
    );

    // Roles that allow a specific built-in exec tool (`proj.pull`) or a live exec extension
    // (`ops.deploy` matched by `ops.*`) are both caught and named in the warning.
    let defined = laptop.run(&[
        "ext.define",
        "name=ops.deploy",
        "description=Deploy service.",
        "effect=exec",
        "cmd=echo deploy",
    ]);
    assert_eq!(defined.code, 0, "{}", defined.stdout);
    let mut policy = fs::read_to_string(config_dir(&laptop).join("policy.toml")).unwrap();
    policy.push_str(
        "\n[roles.puller]\nallow = [\"proj.pull\"]\n\
         [roles.deployer]\nallow = [\"ops.*\"]\n",
    );
    laptop.write_config("policy.toml", &policy);

    let after_ext = laptop.run(&["meta.doctor", "quick=true"]);
    assert_eq!(after_ext.code, 0, "{}", after_ext.stderr);
    let ext_warn = after_ext.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == json!("policy exec roles"))
        .unwrap()
        .clone();
    let ext_detail = ext_warn["detail"].as_str().unwrap();
    assert!(ext_detail.contains("puller (proj.pull)"), "{ext_warn}");
    assert!(ext_detail.contains("deployer (ops.deploy)"), "{ext_warn}");
}

fn secret_locations_refused_and_skipped_in_recursive_tools() {
    let home = Home::new();
    let user_home = home.home();

    fs::create_dir_all(user_home.join(".ssh")).unwrap();
    fs::write(user_home.join(".ssh").join("id_ed25519"), "SECRET_SSH_KEY").unwrap();
    fs::write(user_home.join(".claude.json"), "SECRET_CLAUDE_TOKEN").unwrap();
    fs::write(
        user_home.join("projects").join("app").join("pub.txt"),
        "PUBLIC_NOTE",
    )
    .unwrap();

    home.write_config(
        "policy.toml",
        "\
default = \"owner\"

[roles.wide]
allow = [\"effect:read\", \"effect:write\"]

[roles.home_only]
allow = [\"effect:read\"]
paths = [\"~/**\"]

[roles.ssh_allowed]
allow = [\"effect:read\"]
paths = [\"~/.ssh/**\"]

[principals.wide]
role = \"wide\"

[principals.homey]
role = \"home_only\"

[principals.sshuser]
role = \"ssh_allowed\"
",
    );

    let mut home_rpc = home.caller();
    // Direct stat/read on ~/.ssh/id_ed25519 and ~/.claude.json refused for unconfined non-admin and `~/**`.
    for principal in ["wide", "homey"] {
        for target in ["~/.ssh/id_ed25519", "~/.claude.json"] {
            let stat = home_rpc.run(&["fs.stat", &format!("path={target}"), "--as", principal]);
            assert_eq!(stat.code, 1, "{principal} {target}");
            assert_eq!(stat.json()["code"], json!("denied"));
            assert!(
                stat.json()["message"]
                    .as_str()
                    .unwrap()
                    .contains("secret locations"),
                "{}",
                stat.stdout
            );
        }
    }

    // Explicit opt-in in paths allows reading ~/.ssh/id_ed25519.
    let opted_in = home.run(&["fs.read", "path=~/.ssh/id_ed25519", "--as", "sshuser"]);
    assert_eq!(opted_in.code, 0, "{}", opted_in.stdout);
    assert!(
        opted_in.json()["content"]
            .as_str()
            .unwrap()
            .contains("SECRET_SSH_KEY")
    );

    // Recursive tools skip secret locations and report them in `skipped`.
    let listed = home_rpc.run(&["fs.list", "path=~", "hidden=true", "--as", "wide"]);
    assert_eq!(listed.code, 0, "{}", listed.stdout);
    let listed_json = listed.json();
    let skipped = listed_json["skipped"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|p| p.as_str().is_some_and(|s| s.ends_with(".ssh"))),
        "{listed_json}"
    );
    assert!(
        skipped
            .iter()
            .any(|p| p.as_str().is_some_and(|s| s.ends_with(".claude.json"))),
        "{listed_json}"
    );
    assert!(
        !listed_json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == json!(".ssh") || e["name"] == json!(".claude.json")),
        "{listed_json}"
    );

    let found = home_rpc.run(&["fs.find", "path=~", "ignore=false", "--as", "wide"]);
    assert_eq!(found.code, 0, "{}", found.stdout);
    let found_json = found.json();
    assert!(
        !found_json["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["path"].as_str().is_some_and(|s| s.contains("id_ed25519"))),
        "{found_json}"
    );
    assert!(
        found_json["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().is_some_and(|s| s.ends_with(".ssh"))),
        "{found_json}"
    );

    let grepped = home_rpc.run(&[
        "fs.grep",
        "path=~",
        "pattern=SECRET_",
        "ignore=false",
        "--as",
        "wide",
    ]);
    assert_eq!(grepped.code, 0, "{}", grepped.stdout);
    let grepped_json = grepped.json();
    assert!(
        grepped_json["matches"].as_array().unwrap().is_empty(),
        "{grepped_json}"
    );
    assert!(
        grepped_json["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().is_some_and(|s| s.ends_with(".ssh"))),
        "{grepped_json}"
    );

    let manifest = home_rpc.run(&["fs.manifest", "path=~", "--as", "wide"]);
    assert_eq!(manifest.code, 0, "{}", manifest.stdout);
    let manifest_json = manifest.json();
    assert!(
        !manifest_json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"]
                .as_str()
                .is_some_and(|p| p.contains(".ssh") || p.contains(".claude.json"))),
        "{manifest_json}"
    );
    assert!(
        manifest_json["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == json!(".ssh")),
        "{manifest_json}"
    );
    assert!(
        manifest_json["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == json!(".claude.json")),
        "{manifest_json}"
    );

    // Owner (admin) is not blocked.
    let owner_read = home_rpc.run(&["fs.read", "path=~/.ssh/id_ed25519"]);
    assert_eq!(owner_read.code, 0, "{}", owner_read.stdout);

    // Top-level `secrets = [...]` in policy.toml behaves identically to built-in secret locations.
    fs::write(user_home.join(".npmrc"), "//registry/:_authToken=secret").unwrap();
    fs::create_dir_all(user_home.join("custom_vault")).unwrap();
    fs::write(user_home.join("custom_vault").join("secret.txt"), "VAULT").unwrap();
    // `.npmrc` is NOT blocked until the owner adds it to `secrets`.
    assert_eq!(
        home_rpc
            .run(&["fs.read", "path=~/.npmrc", "--as", "wide"])
            .code,
        0
    );

    home.write_config(
        "policy.toml",
        "\
default = \"owner\"
secrets = [\"~/.npmrc\", \"~/custom_vault\", \"~/missing_vault/key.pem\"]

[roles.wide]
allow = [\"effect:read\", \"effect:write\"]

[principals.wide]
role = \"wide\"
",
    );
    let denied_npmrc = home_rpc.run(&["fs.read", "path=~/.npmrc", "--as", "wide"]);
    assert_eq!(denied_npmrc.code, 1);
    assert_eq!(denied_npmrc.json()["code"], json!("denied"));

    let denied_parent = home_rpc.run(&["fs.mkdir", "path=~/missing_vault", "--as", "wide"]);
    assert_eq!(denied_parent.code, 1);
    assert_eq!(denied_parent.json()["code"], json!("denied"));

    let listed_custom = home_rpc.run(&["fs.list", "path=~", "hidden=true", "--as", "wide"]);
    assert_eq!(listed_custom.code, 0, "{}", listed_custom.stdout);
    assert!(
        listed_custom.json()["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().is_some_and(|s| s.ends_with("custom_vault"))),
        "{}",
        listed_custom.stdout
    );
}

fn fleet_sync_ext_define_dotted_filename_runs_on_peer() {
    let laptop = Home::new();
    let pi = Home::new();

    laptop.write_config("node.toml", "name = \"laptop\"\n");
    pi.write_config("node.toml", "name = \"pi\"\n");
    let fleet_toml = format!("[machines.pi]\ncommand = {}\n", toml_argv(&run_argv(&pi)));
    laptop.write_config("fleet.toml", &fleet_toml);

    // Define an extension tool using ext.define, which writes tools.d/<family>.<verb>.toml.
    let defined = laptop.run(&[
        "ext.define",
        "name=demo.greet",
        "description=Greet from synced extension.",
        "effect=read",
        "cmd=echo hello_from_synced_ext",
    ]);
    assert_eq!(defined.code, 0, "{}", defined.stdout);
    assert!(
        config_dir(&laptop)
            .join("tools.d")
            .join("demo.greet.toml")
            .is_file()
    );

    // config.list must include the dotted tools.d filename.
    let listed = laptop.run(&["config.list"]);
    assert_eq!(listed.code, 0, "{}", listed.stdout);
    assert!(
        listed.json()["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|doc| doc == &json!("tools.d/demo.greet.toml")),
        "{}",
        listed.stdout
    );

    // Default fleet.sync push discovers and syncs tools.d/demo.greet.toml to pi.
    let pushed = laptop.run(&["fleet.sync", "direction=push"]);
    assert_eq!(pushed.code, 0, "{}", pushed.stdout);
    assert_eq!(
        pushed.json()["results"]["pi"]["tools.d/demo.greet.toml"]["status"],
        json!("pushed"),
        "{}",
        pushed.stdout
    );
    assert!(
        config_dir(&pi)
            .join("tools.d")
            .join("demo.greet.toml")
            .is_file()
    );

    // The synced extension tool executes on pi.
    let ran = pi.run(&["demo.greet"]);
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    assert!(
        ran.json()["output"]
            .as_str()
            .unwrap_or_default()
            .contains("hello_from_synced_ext"),
        "{}",
        ran.stdout
    );
}

fn config_write_and_sync_validate_tools_d_strictly() {
    let laptop = Home::new();
    let pi = Home::new();

    laptop.write_config("node.toml", "name = \"laptop\"\n");
    pi.write_config("node.toml", "name = \"pi\"\n");
    let fleet_toml = format!("[machines.pi]\ncommand = {}\n", toml_argv(&run_argv(&pi)));
    laptop.write_config("fleet.toml", &fleet_toml);

    let mut laptop_rpc = laptop.caller();
    // 1. Reserved family refused.
    let reserved = laptop_rpc.run(&[
        "config.write",
        "document=tools.d/meta.evil.toml",
        "content=name = \"meta.evil\"\ndescription = \"Evil.\"\neffect = \"read\"\ncmd = \"echo x\"\n",
    ]);
    assert_eq!(reserved.code, 1, "{}", reserved.stdout);
    assert!(
        reserved.json()["message"]
            .as_str()
            .unwrap_or_default()
            .contains("reserved"),
        "{}",
        reserved.stdout
    );

    // 2. Built-in tool shadowing refused (including non-reserved families such as config.* and agent.*).
    for builtin in ["config.read", "agent.list"] {
        let shadow = laptop_rpc.run(&[
            "config.write",
            &format!("document=tools.d/{builtin}.toml"),
            &format!(
                "content=name = \"{builtin}\"\ndescription = \"Shadow.\"\neffect = \"read\"\ncmd = \"echo x\"\n"
            ),
        ]);
        assert_eq!(shadow.code, 1, "{builtin}: {}", shadow.stdout);
        assert!(
            shadow.json()["message"]
                .as_str()
                .unwrap_or_default()
                .contains("built-in"),
            "{builtin}: {}",
            shadow.stdout
        );
    }

    // 3. Unknown field refused.
    let unknown = laptop_rpc.run(&[
        "config.write",
        "document=tools.d/demo.bad.toml",
        "content=name = \"demo.bad\"\ndescription = \"Bad.\"\neffect = \"read\"\ncmd = \"echo x\"\nextra = 1\n",
    ]);
    assert_eq!(unknown.code, 1, "{}", unknown.stdout);

    // 4. File name stem mismatch refused.
    let mismatch = laptop_rpc.run(&[
        "config.write",
        "document=tools.d/aaa.toml",
        "content=name = \"demo.greet\"\ndescription = \"Greet.\"\neffect = \"read\"\ncmd = \"echo hi\"\n",
    ]);
    assert_eq!(mismatch.code, 1, "{}", mismatch.stdout);
    assert!(
        mismatch.json()["message"]
            .as_str()
            .unwrap_or_default()
            .contains("does not match file name stem"),
        "{}",
        mismatch.stdout
    );

    // 5. Duplicate tool name already defined in another tools.d file on pi is refused by sync.
    let def_toml =
        "name = \"demo.greet\"\ndescription = \"Greet.\"\neffect = \"read\"\ncmd = \"echo hi\"\n";
    fs::create_dir_all(config_dir(&pi).join("tools.d")).unwrap();
    fs::write(config_dir(&pi).join("tools.d").join("alias.toml"), def_toml).unwrap();
    fs::create_dir_all(config_dir(&laptop).join("tools.d")).unwrap();
    fs::write(
        config_dir(&laptop).join("tools.d").join("demo.greet.toml"),
        def_toml,
    )
    .unwrap();

    let pushed = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "documents=[\"tools.d/demo.greet.toml\"]",
    ]);
    assert_eq!(pushed.code, 0, "{}", pushed.stdout);
    let entry = &pushed.json()["results"]["pi"]["tools.d/demo.greet.toml"];
    assert_eq!(entry["status"], json!("error"), "{entry}");
    assert!(
        entry["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("already defined"),
        "{entry}"
    );
    assert!(
        !config_dir(&pi)
            .join("tools.d")
            .join("demo.greet.toml")
            .exists()
    );
}

fn a_misspelt_policy_rule_is_refused_when_written_and_said_when_synced() {
    const KNOWN: &str = "[principals.phone]\nrole = \"ops\"\n\n\
         [roles.ops]\nallow = [\"*\"]\ndeny = [\"effect:destroy\"]\n";
    let misspelt = KNOWN.replace("destroy", "destory");

    let laptop = Home::new();
    let pi = Home::new();
    laptop.write_config("node.toml", "name = \"laptop\"\n");
    pi.write_config("node.toml", "name = \"pi\"\n");
    laptop.write_config(
        "fleet.toml",
        &format!("[machines.pi]\ncommand = {}\n", toml_argv(&run_argv(&pi))),
    );
    for home in [&laptop, &pi] {
        home.write_config("policy.toml", KNOWN);
    }
    let policy_of = |home: &Home| fs::read_to_string(config_dir(home).join("policy.toml")).unwrap();
    let mut rpc = laptop.caller();
    let mut write = |content: &str, more: &[&str]| {
        let content = format!("content={content}");
        let mut args = vec!["config.write", "document=policy.toml", &content];
        args.extend_from_slice(more);
        let run = rpc.run(&args);
        (run.code, run.json())
    };
    let says_what_it_costs = |reply: &Value| {
        let warnings = reply["warnings"]
            .as_array()
            .unwrap_or_else(|| panic!("{reply}"));
        assert_eq!(warnings.len(), 1, "{reply}");
        let text = warnings[0].as_str().unwrap();
        for part in ["\"effect:destory\"", "the role ops is refused as a whole"] {
            assert!(text.contains(part), "{part}: {reply}");
        }
    };

    // Written here or on another machine: refused before anything is replaced, and by name.
    for (on, home) in [(&[][..], &laptop), (&["--on", "pi"][..], &pi)] {
        let (code, error) = write(&misspelt, on);
        assert_eq!(code, 1, "{error}");
        assert_eq!(error["code"], json!("invalid_args"), "{error}");
        let message = error["message"].as_str().unwrap();
        for part in ["\"effect:destory\"", "ops", "deny", "read, write"] {
            assert!(message.contains(part), "{part}: {error}");
        }
        assert!(error["hint"].as_str().unwrap().contains("accept_unread"));
        assert_eq!(policy_of(home), KNOWN);
    }
    assert_eq!(laptop.run(&["meta.version", "--as", "phone"]).code, 0);
    let (code, reply) = write(KNOWN, &[]);
    assert_eq!((code, reply.get("warnings")), (0, None), "{reply}");

    // Whoever means it can say so, and is told what it costs. From then on the rule is part of
    // the file, which does not get in the way of another change.
    let (code, reply) = write(&misspelt, &["accept_unread=true"]);
    assert_eq!(code, 0, "{reply}");
    says_what_it_costs(&reply);
    let changed = format!("{misspelt}\n[roles.observer]\nallow = [\"effect:read\"]\n");
    let (code, reply) = write(&changed, &[]);
    assert_eq!(code, 0, "{reply}");
    says_what_it_costs(&reply);
    let (code, error) = write(&changed.replace("effect:read", "effect:raed"), &[]);
    assert_eq!(code, 1, "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("raed"), "{error}");
    assert!(!message.contains("destory"), "only the new one: {error}");

    // A sync carries it on, since it can come from a machine that is a version ahead, and says so.
    let mut sync = |args: &[&str]| {
        let mut full = vec!["fleet.sync", "documents=[\"policy.toml\"]", "force=true"];
        full.extend_from_slice(args);
        let run = rpc.run(&full);
        assert_eq!(run.code, 0, "{}", run.stdout);
        run.json()["results"]["pi"]["policy.toml"].clone()
    };
    let pushed = sync(&["direction=push"]);
    assert_eq!(pushed["status"], json!("pushed"), "{pushed}");
    says_what_it_costs(&pushed);
    assert_eq!(policy_of(&pi), changed);

    laptop.write_config("policy.toml", KNOWN);
    for (dry_run, left) in [("dry_run=true", KNOWN), ("dry_run=false", &changed)] {
        let pulled = sync(&["direction=pull", "from=pi", dry_run]);
        assert_eq!(pulled["status"], json!("pulled"), "{pulled}");
        says_what_it_costs(&pulled);
        assert_eq!(policy_of(&laptop), left);
    }
}

fn fleet_sync_expect_absent_race_directional_status_and_only_one_side() {
    let laptop = Home::new();
    let pi = Home::new();
    let racer = Home::new();

    laptop.write_config("node.toml", "name = \"laptop\"\n");
    pi.write_config("node.toml", "name = \"pi\"\n");
    racer.write_config("node.toml", "name = \"racer\"\n");

    let racer_projects_path = config_dir(&racer).join("projects.toml");
    let racer_created = "[projects.raced.on]\nracer = \"~/projects/raced\"\n";
    let racer_argv = vec![
        self_exe(),
        HELPER_FLAG.to_owned(),
        "race-create".to_owned(),
        LEGION_BIN.to_owned(),
        racer
            .state()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        racer.home().to_string_lossy().into_owned(),
        racer_projects_path.to_string_lossy().into_owned(),
        racer_created.to_owned(),
    ];

    let fleet_toml = format!(
        "[machines.pi]\ncommand = {}\n\n[machines.racer]\ncommand = {}\n",
        toml_argv(&run_argv(&pi)),
        toml_argv(&racer_argv),
    );
    laptop.write_config("fleet.toml", &fleet_toml);

    let mut laptop_rpc = laptop.caller();
    // 1. Direct config.write with expect_absent=true creates once, then returns conflict.
    let v1 = "[projects.app.on]\nlaptop = \"~/projects/app\"\n";
    let created = laptop.run(&[
        "config.write",
        "document=projects.toml",
        &format!("content={v1}"),
        "expect_absent=true",
    ]);
    assert_eq!(created.code, 0, "{}", created.stdout);

    let exists_conflict = laptop_rpc.run(&[
        "config.write",
        "document=projects.toml",
        "content=[projects.other.on]\nlaptop = \"~/projects/other\"\n",
        "expect_absent=true",
    ]);
    assert_eq!(exists_conflict.code, 1, "{}", exists_conflict.stdout);
    assert_eq!(exists_conflict.json()["code"], json!("conflict"));
    assert_eq!(
        fs::read_to_string(config_dir(&laptop).join("projects.toml")).unwrap(),
        v1
    );

    // Combining expect_hash and expect_absent is refused with invalid_args.
    let both_preconds = laptop_rpc.run(&[
        "config.write",
        "document=projects.toml",
        &format!("content={v1}"),
        &format!("expect_hash={}", created.json()["hash"].as_str().unwrap()),
        "expect_absent=true",
    ]);
    assert_eq!(both_preconds.code, 1, "{}", both_preconds.stdout);
    assert_eq!(both_preconds.json()["code"], json!("invalid_args"));

    // 2. Pushing to a peer where the file appears between config.read and config.write conflicts
    // because fleet.sync sends expect_absent=true; the peer's newly created file stays intact.
    let race_push = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "machines=[\"racer\"]",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(race_push.code, 0, "{}", race_push.stdout);
    assert_eq!(
        race_push.json()["results"]["racer"]["projects.toml"]["status"],
        json!("conflict"),
        "{}",
        race_push.stdout
    );
    assert_eq!(
        fs::read_to_string(&racer_projects_path).unwrap(),
        racer_created
    );

    // 3. Directional status: same -> changed_here -> changed_there -> both.
    let push_pi = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "machines=[\"pi\"]",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(
        push_pi.json()["results"]["pi"]["projects.toml"]["status"],
        json!("pushed")
    );

    let local_edit = "[projects.app.on]\nlaptop = \"~/projects/app_local\"\n";
    laptop.write_config("projects.toml", local_edit);
    let st_here = laptop_rpc.run(&[
        "fleet.sync",
        "machines=[\"pi\"]",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(
        st_here.json()["results"]["pi"]["projects.toml"]["status"],
        json!("changed_here"),
        "{}",
        st_here.stdout
    );

    laptop.write_config("projects.toml", v1);
    let remote_edit = "[projects.app.on]\npi = \"~/projects/app_pi\"\n";
    pi.write_config("projects.toml", remote_edit);
    let st_there = laptop_rpc.run(&[
        "fleet.sync",
        "machines=[\"pi\"]",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(
        st_there.json()["results"]["pi"]["projects.toml"]["status"],
        json!("changed_there"),
        "{}",
        st_there.stdout
    );

    laptop.write_config("projects.toml", local_edit);
    let st_both = laptop_rpc.run(&[
        "fleet.sync",
        "machines=[\"pi\"]",
        "documents=[\"projects.toml\"]",
    ]);
    assert_eq!(
        st_both.json()["results"]["pi"]["projects.toml"]["status"],
        json!("both"),
        "{}",
        st_both.stdout
    );

    // 4. Removal of a tools.d file is never propagated and status reports only_here / only_there.
    let one_def =
        "name = \"demo.one\"\ndescription = \"One.\"\neffect = \"read\"\ncmd = \"echo 1\"\n";
    let two_def =
        "name = \"demo.two\"\ndescription = \"Two.\"\neffect = \"read\"\ncmd = \"echo 2\"\n";
    fs::create_dir_all(config_dir(&laptop).join("tools.d")).unwrap();
    fs::write(
        config_dir(&laptop).join("tools.d").join("demo.one.toml"),
        one_def,
    )
    .unwrap();
    fs::write(
        config_dir(&laptop).join("tools.d").join("demo.two.toml"),
        two_def,
    )
    .unwrap();

    let push_tools = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "machines=[\"pi\"]",
        "documents=[\"tools.d/demo.one.toml\",\"tools.d/demo.two.toml\"]",
    ]);
    assert_eq!(
        push_tools.json()["results"]["pi"]["tools.d/demo.one.toml"]["status"],
        json!("pushed")
    );
    assert_eq!(
        push_tools.json()["results"]["pi"]["tools.d/demo.two.toml"]["status"],
        json!("pushed")
    );

    // Remove demo.one locally and demo.two on pi.
    fs::remove_file(config_dir(&laptop).join("tools.d").join("demo.one.toml")).unwrap();
    fs::remove_file(config_dir(&pi).join("tools.d").join("demo.two.toml")).unwrap();

    let st_removed = laptop_rpc.run(&["fleet.sync", "machines=[\"pi\"]"]);
    let st_pi = &st_removed.json()["results"]["pi"];
    assert_eq!(
        st_pi["tools.d/demo.one.toml"]["status"],
        json!("only_there"),
        "{st_pi}"
    );
    assert_eq!(
        st_pi["tools.d/demo.two.toml"]["status"],
        json!("only_here"),
        "{st_pi}"
    );

    // Push does not delete demo.one on pi; pull does not delete demo.two on laptop.
    let push_after_rm = laptop_rpc.run(&[
        "fleet.sync",
        "direction=push",
        "machines=[\"pi\"]",
        "documents=[\"tools.d/demo.one.toml\"]",
    ]);
    assert_eq!(
        push_after_rm.json()["results"]["pi"]["tools.d/demo.one.toml"]["status"],
        json!("only_there")
    );
    assert!(
        config_dir(&pi)
            .join("tools.d")
            .join("demo.one.toml")
            .is_file()
    );

    let pull_after_rm = laptop_rpc.run(&[
        "fleet.sync",
        "direction=pull",
        "from=pi",
        "documents=[\"tools.d/demo.two.toml\"]",
    ]);
    assert_eq!(
        pull_after_rm.json()["results"]["pi"]["tools.d/demo.two.toml"]["status"],
        json!("only_here")
    );
    assert!(
        config_dir(&laptop)
            .join("tools.d")
            .join("demo.two.toml")
            .is_file()
    );

    // Tool description states that removal of a tools.d file is never propagated.
    let help = laptop.run(&["help", "fleet.sync", "--json"]);
    assert_eq!(help.code, 0, "{}", help.stdout);
    let help_json = help.json();
    let desc = help_json["description"].as_str().unwrap();
    assert!(desc.contains("never propagated"), "{desc}");
    assert!(
        desc.contains("only_here") && desc.contains("only_there"),
        "{desc}"
    );
}

fn non_admin_cannot_create_or_link_secret_ancestors_in_any_tool() {
    let home = Home::new();
    let user_home = home.home();

    home.write_config(
        "policy.toml",
        "\
default = \"owner\"

[roles.wide]
allow = [\"effect:read\", \"effect:write\", \"effect:destroy\"]

[principals.wide]
role = \"wide\"
",
    );

    let fake = user_home.join("projects").join("fake");
    let src = user_home.join("projects").join("src");
    let src_file = user_home.join("projects").join("payload.txt");
    let src_dir = user_home.join("projects").join("plain_dir");
    fs::create_dir_all(&fake).unwrap();
    fs::create_dir_all(src.join(".gemini")).unwrap();
    fs::create_dir_all(src.join(".local").join("share")).unwrap();
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(&src_file, "payload").unwrap();
    fs::write(src.join(".docker"), "not-a-dir").unwrap();
    fs::write(src.join(".local").join("share").join("note.txt"), "hi").unwrap();
    fs::write(src.join("ok.txt"), "allowed").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&fake, src.join(".codex")).unwrap();
        std::os::unix::fs::symlink(&fake, user_home.join("projects").join("codex_link")).unwrap();
    }

    let mut home_rpc = home.caller();
    // 1. unpack (`fs.transfer` directory into `~/`): refuses `.codex` symlink, `.gemini` dir,
    // `.docker` file, and `.local/share/note.txt` (missing parent `.local/share`), while still
    // transferring benign `ok.txt`.
    let xfer_dir = home_rpc.run(&[
        "fs.transfer",
        "from=~/projects/src/",
        "to=~/",
        "--as",
        "wide",
    ]);
    assert_eq!(xfer_dir.code, 0, "{}", xfer_dir.stdout);
    assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    assert!(fs::symlink_metadata(user_home.join(".gemini")).is_err());
    assert!(fs::symlink_metadata(user_home.join(".docker")).is_err());
    assert!(fs::symlink_metadata(user_home.join(".local")).is_err());
    assert_eq!(
        fs::read_to_string(user_home.join("ok.txt")).unwrap(),
        "allowed"
    );

    // 2. put (`fs.transfer` single file to `~/.codex` and `~/.codex/note.txt`): refused.
    for target in ["~/.codex", "~/.codex/note.txt"] {
        let put_res = home_rpc.run(&[
            "fs.transfer",
            "from=~/projects/payload.txt",
            &format!("to={target}"),
            "--as",
            "wide",
        ]);
        assert_eq!(put_res.code, 1, "put {target}: {}", put_res.stdout);
        assert_eq!(put_res.json()["code"], json!("denied"), "put {target}");
        assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    }

    // 3. fs.write with parents=true to `~/.codex/note.txt` and direct file `~/.codex`: refused.
    for args in [
        vec![
            "fs.write",
            "path=~/.codex/note.txt",
            "content=hi",
            "parents=true",
            "--as",
            "wide",
        ],
        vec!["fs.write", "path=~/.codex", "content=hi", "--as", "wide"],
    ] {
        let res = home_rpc.run(&args);
        assert_eq!(res.code, 1, "{args:?}: {}", res.stdout);
        assert_eq!(res.json()["code"], json!("denied"), "{args:?}");
        assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    }

    // 4. fs.mkdir on `~/.codex` and `~/.codex/sub` (parents=true): refused.
    for target in ["~/.codex", "~/.codex/sub"] {
        let res = home_rpc.run(&[
            "fs.mkdir",
            &format!("path={target}"),
            "parents=true",
            "--as",
            "wide",
        ]);
        assert_eq!(res.code, 1, "mkdir {target}: {}", res.stdout);
        assert_eq!(res.json()["code"], json!("denied"), "mkdir {target}");
        assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    }

    // 5. fs.copy file, directory, and symlink to `~/.codex`: all refused.
    // Windows cannot create the link without privilege, so the symlink case runs on Unix only.
    let copy_sources: &[(&str, &str, bool)] = if cfg!(unix) {
        &[
            ("file", "~/projects/payload.txt", false),
            ("dir", "~/projects/plain_dir", true),
            ("symlink", "~/projects/codex_link", false),
        ]
    } else {
        &[
            ("file", "~/projects/payload.txt", false),
            ("dir", "~/projects/plain_dir", true),
        ]
    };
    for &(label, from, recursive) in copy_sources {
        let from_arg = format!("from={from}");
        let mut args = vec!["fs.copy", &from_arg, "to=~/.codex", "--as", "wide"];
        if recursive {
            args.push("recursive=true");
        }
        let res = home_rpc.run(&args);
        assert_eq!(res.code, 1, "copy {label}: {}", res.stdout);
        assert_eq!(res.json()["code"], json!("denied"), "copy {label}");
        assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    }

    // 6. fs.move file, directory, and symlink to `~/.codex`: all refused.
    let move_sources: &[(&str, &str)] = if cfg!(unix) {
        &[
            ("file", "~/projects/payload.txt"),
            ("dir", "~/projects/plain_dir"),
            ("symlink", "~/projects/codex_link"),
        ]
    } else {
        &[
            ("file", "~/projects/payload.txt"),
            ("dir", "~/projects/plain_dir"),
        ]
    };
    for &(label, from) in move_sources {
        let from_arg = format!("from={from}");
        let res = home_rpc.run(&["fs.move", &from_arg, "to=~/.codex", "--as", "wide"]);
        assert_eq!(res.code, 1, "move {label}: {}", res.stdout);
        assert_eq!(res.json()["code"], json!("denied"), "move {label}");
        assert!(fs::symlink_metadata(user_home.join(".codex")).is_err());
    }
}

fn meta_update_from_local_binary_replaces_temp_copy_and_keeps_prev() {
    let dir = tempfile::tempdir().unwrap();
    let install_dir = dir.path().join("install");
    let build_dir = dir.path().join("build");
    let legion_home = dir.path().join("legion-home");
    let user_home = dir.path().join("user-home");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(&build_dir).unwrap();
    fs::create_dir_all(&user_home).unwrap();

    let exe_name = if cfg!(windows) {
        "legion.exe"
    } else {
        "legion"
    };
    let installed_bin = install_dir.join(exe_name);
    let candidate_bin = build_dir.join(exe_name);
    fs::copy(LEGION_BIN, &installed_bin).unwrap();
    fs::copy(LEGION_BIN, &candidate_bin).unwrap();

    let run_copy = |args: &[&str]| {
        let out = Command::new(&installed_bin)
            .args(args)
            .env("LEGION_HOME", &legion_home)
            .env("HOME", &user_home)
            .env("USERPROFILE", &user_home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        (out.status.code().unwrap_or(1), stdout, stderr)
    };

    let from_arg = format!("from={}", candidate_bin.display());

    // `from` and `version` together fail with invalid_args.
    let (code, stdout, _) = run_copy(&["meta.update", &from_arg, "version=0.2.0"]);
    assert_eq!(code, 1, "{stdout}");
    let err: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(err["code"], json!("invalid_args"), "{err}");

    // Dry run succeeds without writing `.prev`.
    let (code, stdout, stderr) = run_copy(&["meta.update", &from_arg, "dry_run=true"]);
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let dry: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(dry["dry_run"], json!(true), "{dry}");
    assert_eq!(dry["updated"], json!(false), "{dry}");
    assert_eq!(dry["installed_version"], json!(env!("CARGO_PKG_VERSION")));
    assert!(!install_dir.join(format!("{exe_name}.prev")).exists());

    // Real local update replaces the temp copy and keeps `.prev`.
    let (code, stdout, stderr) = run_copy(&["meta.update", &from_arg]);
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    let updated: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(updated["dry_run"], json!(false), "{updated}");
    assert_eq!(updated["updated"], json!(true), "{updated}");
    assert_eq!(
        updated["installed_version"],
        json!(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        updated.get("build").and_then(Value::as_str),
        option_env!("LEGION_BUILD_ID")
    );
    assert!(install_dir.join(format!("{exe_name}.prev")).is_file());
    assert!(
        legion_home
            .join("state")
            .join("version-floor.json")
            .is_file()
    );
}
