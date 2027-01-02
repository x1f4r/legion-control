//! `legion <tool>`, `legion tools` and `legion help`, run as a user would run them.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{Home, PATIENCE, ends_with};
use serde_json::{Value, json};

const POLICY: &str = r#"
[principals.phone]
role = "observer"

[principals."agent:claude"]
role = "operator"

[roles.observer]
allow = ["effect:read"]

[roles.operator]
allow = ["effect:read", "effect:write"]
deny = ["test.write_path", "audit.*"]
paths = ["~/projects/**"]
"#;

#[test]
fn a_call_prints_its_result_as_json_when_stdout_is_not_a_terminal() {
    let home = Home::new();
    let run = home.run(&["meta.version"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let version = run.json();
    assert_eq!(version["name"], json!("legion"));
    assert_eq!(version["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(
        version.get("build").and_then(Value::as_str),
        option_env!("LEGION_BUILD_ID")
    );
    assert_eq!(run.stdout.lines().count(), 1);
}

#[test]
fn tools_and_help_describe_the_registry() {
    let home = Home::new();
    let tools = home.run(&["tools"]);
    assert_eq!(tools.code, 0);
    let names: Vec<String> = tools.json()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|spec| spec["name"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "audit.tail",
        "meta.doctor",
        "meta.version",
        "meta.whoami",
        "test.echo",
    ] {
        assert!(
            names.contains(&expected.to_owned()),
            "{expected} missing from {names:?}"
        );
    }

    let reads = home
        .run(&["tools", "family=fs", "effect=read", "--json"])
        .json();
    let matches = reads["tools"].as_array().unwrap();
    assert!(matches.iter().any(|s| s["name"] == "fs.read"));
    assert!(
        matches
            .iter()
            .all(|s| s["effect"] == "read" && s["name"].as_str().unwrap().starts_with("fs."))
    );
    assert_ne!(home.run(&["tools", "effect=bogus"]).code, 0);
    let help = home.run(&["help", "audit.tail"]);
    assert_eq!(help.code, 0);
    let spec = help.json();
    assert_eq!(spec["effect"], json!("read"));
    assert_eq!(
        spec["input_schema"]["properties"]["limit"]["default"],
        json!(20)
    );

    let unknown = home.run(&["help", "nope.nothing"]);
    assert_eq!(unknown.code, 1);
    assert_eq!(unknown.json()["code"], json!("unknown_tool"));

    let usage = home.run(&["help"]);
    assert_eq!(usage.code, 0);
    assert!(usage.stdout.starts_with("Usage:"));
    let version = home.run(&["--version"]);
    assert_eq!(
        version.stdout.trim(),
        legion_core::format_version_line(legion_core::VERSION, option_env!("LEGION_BUILD_ID"))
    );
    if let Some(build) = option_env!("LEGION_BUILD_ID") {
        let rev = build.strip_suffix(", modified").unwrap_or(build);
        assert_eq!(rev.len(), 12, "unexpected build string: {build}");
        assert!(rev.bytes().all(|b| b.is_ascii_hexdigit()), "{build}");
    }
}

#[test]
fn key_value_arguments_are_json_when_they_parse_and_strings_otherwise() {
    let home = Home::new();
    let run = home.run(&[
        "test.echo",
        "n=42",
        "ratio=0.5",
        "ok=false",
        "nothing=null",
        "list=[1,\"two\"]",
        "object={\"a\":{\"b\":1}}",
        "path=/tmp/x y",
        "quoted=\"42\"",
        "empty=",
        "expr=a=b",
    ]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        run.json(),
        json!({
            "n": 42, "ratio": 0.5, "ok": false, "nothing": null, "list": [1, "two"],
            "object": {"a": {"b": 1}}, "path": "/tmp/x y", "quoted": "42", "empty": "", "expr": "a=b"
        })
    );
}

#[test]
fn args_takes_the_whole_object_from_the_command_line_or_stdin() {
    let home = Home::new();
    let inline = home.run(&[
        "test.echo",
        "--args",
        r#"{"n": "42", "deep": [{"x": null}]}"#,
    ]);
    assert_eq!(inline.json(), json!({"n": "42", "deep": [{"x": null}]}));
    let piped = home.run_with_stdin(&["test.echo", "--args", "-"], "{\"from\": \"stdin\"}\n");
    assert_eq!(piped.json(), json!({"from": "stdin"}));
}

#[test]
fn a_command_line_that_cannot_run_exits_2_with_a_message_on_stderr() {
    let home = Home::new();
    for line in [
        &[][..],
        &["frob"],
        &["meta.version", "--frob"],
        &["meta.version", "stray"],
        &["test.echo", "a=1", "a=2"],
        &["test.echo", "a=1", "--args", "{}"],
        &["test.echo", "--args", "[1]"],
        &["test.echo", "--args", "{not json"],
        &["meta.version", "--as", "two words"],
        &["meta.version", "--on", "tower,"],
    ] {
        let run = home.run(line);
        assert_eq!(run.code, 2, "{line:?}: {}", run.stdout);
        assert!(run.stdout.is_empty(), "{line:?}");
        assert!(
            run.stderr.starts_with("legion: "),
            "{line:?}: {}",
            run.stderr
        );
    }
    let piped = home.run_with_stdin(&["test.echo", "--args", "-"], "nope");
    assert_eq!(piped.code, 2);
    // Nothing was called, so nothing was recorded.
    assert!(home.audit().is_empty());
}

#[test]
fn a_tool_error_exits_1_with_the_error_object_on_stdout() {
    let home = Home::new();
    let unknown = home.run(&["meta.versoin"]);
    assert_eq!(unknown.code, 1);
    let error = unknown.json();
    assert_eq!(error["code"], json!("unknown_tool"));
    assert!(error["hint"].as_str().unwrap().contains("meta.version"));

    let invalid = home.run(&["audit.tail", "limit=lots"]);
    assert_eq!(invalid.code, 1);
    let error = invalid.json();
    assert_eq!(error["code"], json!("invalid_args"));
    assert!(
        error["message"].as_str().unwrap().contains("`limit`"),
        "{error}"
    );
    assert_eq!(error["details"]["field"], json!("limit"));

    let extra = home.run(&["meta.version", "verbose=true"]);
    assert_eq!(extra.json()["code"], json!("invalid_args"));
    assert!(
        extra.json()["message"]
            .as_str()
            .unwrap()
            .contains("`verbose`")
    );
}

#[test]
fn on_runs_here_for_this_node_and_reports_unknown_machines_as_not_found() {
    let home = Home::new();
    home.write_config("node.toml", "name = \"tower\"\n");
    let here = home.run(&["meta.version", "--on", "tower"]);
    assert_eq!(here.code, 0, "{}", here.stdout);
    assert_eq!(here.json()["node"], json!("tower"));

    let unknown = home.run(&["meta.version", "--on", "pi"]);
    assert_eq!(unknown.code, 1);
    let error = unknown.json();
    assert_eq!(error["code"], json!("not_found"));
    assert_eq!(error["machine"], json!("tower"));
    assert!(error["hint"].as_str().unwrap().contains("tower"), "{error}");

    // Partial fan-out success exits 0 and returns per-machine outcomes.
    let partial = home.run(&["meta.version", "--on", "tower,pi"]);
    assert_eq!(partial.code, 0, "{}", partial.stdout);
    let body = partial.json();
    assert_eq!(body["results"]["tower"]["ok"]["node"], json!("tower"));
    assert_eq!(body["results"]["pi"]["error"]["code"], json!("not_found"));

    // Fan-out where every machine fails exits non-zero.
    let all_bad = home.run(&["meta.version", "--on", "pi,laptop"]);
    assert_eq!(all_bad.code, 1, "{}", all_bad.stdout);
    let body = all_bad.json();
    assert_eq!(body["results"]["pi"]["error"]["code"], json!("not_found"));
    assert_eq!(
        body["results"]["laptop"]["error"]["code"],
        json!("not_found")
    );

    // Empty fleet.toml still runs on this node for `--on all`.
    let empty_all = home.run(&["meta.version", "--on", "all"]);
    assert_eq!(empty_all.code, 0, "{}", empty_all.stdout);
    let results = &empty_all.json()["results"];
    assert_eq!(results.as_object().unwrap().len(), 1, "{results}");
    assert_eq!(results["tower"]["ok"]["node"], json!("tower"));
}

#[test]
fn policy_decides_what_each_principal_may_call() {
    let home = Home::new();
    home.write_config("policy.toml", POLICY);
    let code = |args: &[&str]| {
        let run = home.run(args);
        (
            run.code,
            run.json().get("code").cloned().unwrap_or(Value::Null),
        )
    };
    assert_eq!(code(&["meta.version", "--as", "phone"]).0, 0);
    assert_eq!(
        code(&["test.write_path", "path=~/projects/a", "--as", "phone"]),
        (1, json!("denied"))
    );
    // Allowed by its effect, denied by its name: deny wins.
    assert_eq!(
        code(&[
            "test.write_path",
            "path=~/projects/a",
            "--as",
            "agent:claude"
        ]),
        (1, json!("denied"))
    );
    assert_eq!(
        code(&["audit.tail", "--as", "agent:claude"]),
        (1, json!("denied"))
    );
    assert_eq!(code(&["meta.version", "--as", "agent:claude"]).0, 0);
    // A principal the policy does not name is nobody.
    let stranger = home.run(&["meta.version", "--as", "agent:gemini"]);
    assert_eq!(stranger.json()["code"], json!("denied"));
    assert!(
        stranger.json()["message"]
            .as_str()
            .unwrap()
            .contains("nobody")
    );

    let whoami = home.run(&["meta.whoami", "--as", "agent:claude"]).json();
    assert_eq!(whoami["role"], json!("operator"));
    assert_eq!(whoami["paths"], json!(["~/projects"]));
    assert!(
        !whoami["tools"]
            .as_array()
            .unwrap()
            .contains(&json!("test.write_path"))
    );

    // A default that does not delegate cannot be talked out of itself.
    home.write_config("policy.toml", &format!("default = \"phone\"\n{POLICY}"));
    assert_eq!(
        home.run(&["meta.whoami"]).json()["principal"],
        json!("phone")
    );
    assert_eq!(
        code(&["meta.version", "--as", "owner"]),
        (1, json!("denied"))
    );

    // A policy that does not parse fails the call instead of falling back to anything.
    home.write_config("policy.toml", "[roles.observer]\nallow = \"effect:read\"\n");
    let broken = home.run(&["meta.version"]);
    assert_eq!(broken.code, 1);
    let error = broken.json();
    assert_eq!(error["code"], json!("failed"));
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("policy.toml does not parse at line 2"),
        "{error}"
    );
    assert_eq!(error["details"]["line"], json!(2));
}

#[test]
fn a_rule_from_a_newer_version_costs_its_role_and_nobody_else() {
    let home = Home::new();
    home.write_config(
        "policy.toml",
        "default = \"owner\"\n\
         [principals.phone]\nrole = \"observer\"\n\
         [principals.tv]\nrole = \"refused\"\n\
         [roles.observer]\nallow = [\"meta.*\", \"effect:future\"]\n\
         [roles.refused]\nallow = [\"*\"]\ndeny = [\"effect:future\"]\n",
    );
    let called = |tool: &str, who: &str| {
        let run = home.run(&[tool, "--as", who]);
        (run.code, run.json())
    };
    assert_eq!(called("meta.version", "owner").0, 0);
    assert_eq!(called("meta.version", "phone").0, 0);
    assert_eq!(called("sys.info", "phone").1["code"], json!("denied"));
    let (code, error) = called("meta.version", "tv");
    assert_eq!((code, &error["code"]), (1, &json!("denied")));
    assert!(
        error["message"].as_str().unwrap().contains("effect:future"),
        "{error}"
    );

    let doctor = home.run(&["meta.doctor", "only=health"]).json();
    let check = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == json!("policy.unread"))
        .unwrap_or_else(|| panic!("{doctor}"));
    assert_eq!(check["ok"], json!(true), "{check}");
    assert_eq!(check["warning"], json!(true), "{check}");
    for role in ["observer", "refused"] {
        assert!(check["detail"].as_str().unwrap().contains(role), "{check}");
    }
}

#[test]
fn a_confined_role_reaches_only_its_paths() {
    let home = Home::new();
    home.write_config("policy.toml", POLICY);
    let check = |path: &str| {
        home.run(&[
            "test.read_path",
            &format!("path={path}"),
            "--as",
            "agent:claude",
        ])
        .json()
    };
    let inside = check("~/projects/app/main.rs");
    assert!(
        ends_with(
            inside["path"].as_str().unwrap(),
            &["home", "projects", "app", "main.rs"]
        ),
        "{inside}"
    );
    assert_eq!(check("~/.ssh/id")["code"], json!("denied"));
    assert_eq!(check("~/projects/../.ssh/id")["code"], json!("denied"));
    assert_eq!(check("projects/app")["code"], json!("invalid_args"));
    let owner = home.run(&["test.read_path", "path=~/.ssh/id"]).json();
    assert!(
        ends_with(owner["path"].as_str().unwrap(), &["home", ".ssh", "id"]),
        "{owner}"
    );
}

#[test]
fn every_call_is_audited_with_contents_and_secrets_replaced_by_their_size() {
    let home = Home::new();
    home.write_config("policy.toml", POLICY);
    let run = home.run(&[
        "test.echo",
        "path=~/notes.txt",
        "content=twelve bytes",
        "token=abc123",
        "argv=[\"mysql\",\"--password=hunter2\"]",
    ]);
    assert_eq!(run.code, 0);
    // The result itself is not redacted: only what is kept.
    assert_eq!(run.json()["token"], json!("abc123"));
    home.run(&["meta.version", "--as", "phone"]);
    home.run(&["test.write_path", "path=/x", "--as", "phone"]);

    let audit = home.audit();
    assert_eq!(audit.len(), 3);
    let first = &audit[0];
    assert_eq!(first["principal"], json!("owner"));
    assert_eq!(first["door"], json!("cli"));
    assert_eq!(first["tool"], json!("test.echo"));
    assert_eq!(first["outcome"], json!("ok"));
    assert_eq!(
        first["args"],
        json!({
            "path": "~/notes.txt",
            "content": {"redacted_bytes": 12},
            "token": {"redacted_bytes": 6},
            "argv": ["mysql", {"redacted_bytes": 18}]
        })
    );
    assert!(
        !std::fs::read_to_string(home.state().join("audit.jsonl"))
            .unwrap()
            .contains("hunter2")
    );
    assert_eq!(audit[1]["principal"], json!("phone"));
    assert_eq!(audit[2]["outcome"], json!("denied"));
    assert!(
        audit[2]["message"]
            .as_str()
            .unwrap()
            .contains("phone may not use test.write_path")
    );

    // And audit.tail reads it back.
    let tail = home.run(&["audit.tail", "outcome=denied"]).json();
    assert_eq!(tail["entries"].as_array().unwrap().len(), 1);
    assert_eq!(tail["entries"][0]["tool"], json!("test.write_path"));
}

#[test]
fn every_example_config_and_extension_loads_with_real_loaders() {
    use std::path::Path;

    use legion_core::config::{NodeFile, parse};
    use legion_core::policy::Policy;
    use legion_core::tokens::Tokens;
    use legion_net::config::FleetFile;
    use legion_tools::ext::def::parse_toml;
    use legion_tools::proj::ProjectsFile;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("examples")
        .join("legion");

    let load = |name: &str| {
        let path = root.join(name);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        (path, bytes)
    };

    let (path, bytes) = load("node.toml");
    let node = parse::<NodeFile>(&path, &bytes).unwrap();
    assert_eq!(node.name_or_host().as_str(), "tower");

    let (path, bytes) = load("policy.toml");
    let policy = parse::<Policy>(&path, &bytes).unwrap();
    assert!(!policy.roles.is_empty());

    let (path, bytes) = load("fleet.toml");
    let fleet = parse::<FleetFile>(&path, &bytes).unwrap();
    assert!(fleet.machine("pi").is_some());
    assert!(fleet.machine("tower").is_some());
    assert!(fleet.machine("shed").is_some());
    assert!(fleet.machine("studio").is_some());

    let (path, bytes) = load("projects.toml");
    let projects = parse::<ProjectsFile>(&path, &bytes).unwrap();
    assert!(projects.projects.contains_key("site"));

    let (path, bytes) = load("tokens.toml");
    let tokens = parse::<Tokens>(&path, &bytes).unwrap();
    assert!(!tokens.tokens.is_empty());

    let registry = legion_tools::registry();
    let is_builtin = |name: &str| registry.get(name).is_some();
    let tools_dir = root.join("tools.d");
    let mut ext_count = 0usize;
    for entry in std::fs::read_dir(&tools_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let def = parse_toml(&bytes, &is_builtin)
            .unwrap_or_else(|error| panic!("{} failed to load: {}", path.display(), error.reason));
        assert!(!def.name.is_empty());
        ext_count += 1;
    }
    assert!(
        ext_count >= 2,
        "expected at least two example files in {}",
        tools_dir.display()
    );
}

#[test]
fn thumb_reports_unsupported_with_hint_when_ffmpeg_is_not_on_path() {
    let home = Home::new();
    let clip = home.home().join("clip.mp4");
    std::fs::write(&clip, b"not decoded without ffmpeg").unwrap();

    let payload = json!({"paths": [clip.to_string_lossy()]}).to_string();
    let output = home
        .command(&["fs.thumb", "--args", &payload])
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    let err = &reply["results"][0]["error"];
    assert_eq!(err["code"], json!("unsupported"), "{reply}");
    let hint = err["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("ffmpeg"), "expected ffmpeg hint: {reply}");
}

#[test]
fn fav_follows_external_rename_and_reports_bin_through_real_cli() {
    // The search for a favourite that moved gets 150 ms, and is not repeated for a minute after it
    // was cut off. So every try has a home of its own.
    let deadline = std::time::Instant::now() + PATIENCE;
    while let Err(missed) = rename_and_bin_a_favourite() {
        assert!(std::time::Instant::now() < deadline, "{missed}");
    }
}

/// Renames a favourite outside Legion and then moves it to the bin. An error says after which of
/// the two `fav.list` went on calling it missing, as it does once its search was cut off.
fn rename_and_bin_a_favourite() -> Result<(), String> {
    let home = Home::new_strict();
    let only_missing = |entries: &[Value], path: &str| {
        entries
            .iter()
            .any(|e| e["path"] == json!(path) && e["gone"] == json!("missing"))
    };
    let notes = home.home().join("projects").join("app");
    let plan = notes.join("plan.md");
    std::fs::write(&plan, "# Plan\n").unwrap();

    // Skip only if the runner's filesystem does not report birth times or stable identity.
    if legion_os::file_id::birth_time(&plan).is_none()
        || !legion_os::fs_kind::supports_stable_file_identity(&plan)
    {
        return Ok(());
    }

    let plan_str = plan.to_string_lossy().into_owned();
    let add_args = json!({
        "path": plan_str,
        "label": "Roadmap",
        "pinned": true,
    })
    .to_string();
    let added = home.run(&["fav.add", "--args", &add_args]);
    assert_eq!(added.code, 0, "stderr: {}", added.stderr);

    // Rename outside Legion.
    let roadmap = notes.join("roadmap.md");
    let roadmap_str = roadmap.to_string_lossy().into_owned();
    std::fs::rename(&plan, &roadmap).unwrap();

    let mut followed = false;
    let mut last_entries = Vec::new();
    for _ in 0..10 {
        let listed = home.run(&["fav.list"]);
        assert_eq!(listed.code, 0, "stderr: {}", listed.stderr);
        let entries = listed.json()["entries"].as_array().unwrap().clone();
        if let Some(entry) = entries.iter().find(|e| e["path"] == json!(roadmap_str)) {
            assert_eq!(entry["label"], json!("Roadmap"));
            assert_eq!(entry["pinned"], json!(true));
            assert_eq!(entry["exists"], json!(true));
            assert!(entry.get("gone").is_none(), "{entry:?}");
            followed = true;
            break;
        }
        last_entries = entries;
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !followed {
        let missed = format!(
            "expected fav.list to follow external rename to {roadmap_str}; last entries: {last_entries:?}"
        );
        assert!(only_missing(&last_entries, &plan_str), "{missed}");
        return Err(missed);
    }

    // Move into an OS-appropriate bin-shaped folder -> reported as `gone: "bin"`, never followed.
    let bin_dir = if cfg!(windows) {
        home.home().join("$Recycle.Bin")
    } else if cfg!(target_os = "macos") {
        home.home().join(".Trash")
    } else {
        home.home()
            .join(".local")
            .join("share")
            .join("Trash")
            .join("files")
    };
    std::fs::create_dir_all(&bin_dir).unwrap();
    let trashed = bin_dir.join("roadmap.md");
    std::fs::rename(&roadmap, &trashed).unwrap();

    // Wait past the persisted newly-missing debounce (250 ms) stamped by the follow pass above,
    // then verify `fav.list` reports `gone: "bin"` without following into trash.
    std::thread::sleep(std::time::Duration::from_millis(260));
    let mut saw_bin = false;
    for _ in 0..20 {
        let listed = home.run(&["fav.list"]);
        assert_eq!(listed.code, 0, "stderr: {}", listed.stderr);
        let entries = listed.json()["entries"].as_array().unwrap().clone();
        if let Some(entry) = entries.iter().find(|e| e["path"] == json!(roadmap_str))
            && entry["exists"] == json!(false)
            && entry["gone"] == json!("bin")
        {
            saw_bin = true;
            break;
        }
        last_entries = entries;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !saw_bin {
        let missed = format!(
            "expected fav.list to report gone=\"bin\" without following into trash; last entries: {last_entries:?}"
        );
        assert!(only_missing(&last_entries, &roadmap_str), "{missed}");
        return Err(missed);
    }
    Ok(())
}

/// The tools for what machines do with each other, with their effects and arguments that each takes.
/// Policies and agents name them, so neither may change any more.
const BETWEEN_MACHINES: &[(&str, &str, &str)] = &[
    (
        "term.open",
        "exec",
        r#"{"run":"top","cwd":"/","env":{"A":"1"},"cols":80,"rows":24,"name":"build"}"#,
    ),
    ("term.list", "read", "{}"),
    (
        "term.read",
        "read",
        r#"{"id":"t1","from":0,"max":4096,"as":"screen"}"#,
    ),
    ("term.send", "exec", r#"{"id":"t1","text":"ls","at":0}"#),
    (
        "term.wait",
        "read",
        r#"{"id":"t1","text":"done","from":0,"timeout_s":1}"#,
    ),
    ("term.resize", "exec", r#"{"id":"t1","cols":100,"rows":30}"#),
    ("term.close", "exec", r#"{"id":"t1"}"#),
    (
        "term.share",
        "admin",
        r#"{"id":"t1","principal":"agent:claude","mode":"watch","minutes":5}"#,
    ),
    (
        "net.publish",
        "admin",
        r#"{"name":"notes","target":"127.0.0.1:3000","kind":"http"}"#,
    ),
    ("net.unpublish", "admin", r#"{"name":"notes"}"#),
    ("net.services", "read", "{}"),
    (
        "net.grant",
        "admin",
        r#"{"principal":"agent:claude","service":"notes"}"#,
    ),
    (
        "net.revoke",
        "admin",
        r#"{"principal":"agent:claude","service":"notes"}"#,
    ),
    (
        "net.forward",
        "exec",
        r#"{"machine":"tower","service":"notes","local_port":8080}"#,
    ),
    (
        "net.listen",
        "exec",
        r#"{"machine":"tower","port":3000,"at":8080}"#,
    ),
    ("net.forwards", "read", "{}"),
    ("net.unforward", "exec", r#"{"id":"f1"}"#),
    (
        "guest.invite",
        "admin",
        r#"{"name":"anna","term":"build","mode":"control","valid":"8h","allow_owner":true}"#,
    ),
    ("guest.list", "admin", "{}"),
    ("guest.remove", "admin", r#"{"name":"anna"}"#),
    ("node.hostkeys", "read", "{}"),
    ("fleet.peers", "read", r#"{"signed":true}"#),
    (
        "fleet.join",
        "admin",
        r#"{"machine":"tower","system":"linux","principal":"agent:claude","replace":true}"#,
    ),
    (
        "fleet.invite",
        "admin",
        r#"{"name":"laptop","system":"linux","principal":"agent:claude","valid":"15m"}"#,
    ),
    ("fleet.invite", "admin", r#"{"off":true}"#),
    (
        "fleet.set",
        "admin",
        r#"{"machine":"pi","system":"linux","principal":"operator","name":"shed","addrs":["192.0.2.10:41414"]}"#,
    ),
    (
        "fleet.relay",
        "admin",
        r#"{"url":"https://relay.example","key":"0101010101010101010101010101010101010101010101010101010101010101","quic_port":7842}"#,
    ),
    (
        "fleet.relay",
        "admin",
        r#"{"url":"https://relay.example","remove":true}"#,
    ),
    (
        "fleet.block",
        "admin",
        r#"{"name":"laptop","stolen":true,"ssh":["ssh-ed25519 AAAA me@laptop"]}"#,
    ),
    (
        "fleet.block",
        "admin",
        r#"{"key":"0101010101010101010101010101010101010101010101010101010101010101","off":true}"#,
    ),
    (
        "fleet.accept",
        "admin",
        r#"{"list":{"v":1,"list":"{}","sig":"00","relay":"{}","relay_sig":"00"},"fleet":"0101010101010101010101010101010101010101010101010101010101010101","replace":true}"#,
    ),
    ("fleet.identity", "admin", r#"{"nonce":"00"}"#),
];

#[test]
fn the_tools_between_machines_are_there_and_say_that_they_cannot_yet() {
    let home = Home::new();
    let tools = home.run(&["tools", "--json"]);
    assert_eq!(tools.code, 0, "{}", tools.stderr);
    let tools = tools.json();
    let specs = tools["tools"].as_array().unwrap();
    for (name, effect, args) in BETWEEN_MACHINES {
        let spec = specs
            .iter()
            .find(|spec| spec["name"] == json!(name))
            .unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(spec["effect"], json!(effect), "{name}");
        let run = home.run(&[name, "--args", args]);
        assert_eq!(run.code, 1, "{name}: {}", run.stdout);
        let answer = run.json();
        assert_eq!(answer["code"], json!("unsupported"), "{name}: {answer}");
        // A misspelt argument is named, and not passed over until the work behind the tool is there.
        let mut wrong: Value = serde_json::from_str(args).unwrap();
        wrong["no_such_argument"] = json!(1);
        let run = home.run(&[name, "--args", &wrong.to_string()]);
        assert_eq!(run.json()["code"], json!("invalid_args"), "{name}");
    }

    // New arguments of tools that were there before.
    for words in [
        &["fleet.remove", "name=tower", "stolen=true"][..],
        &["fleet.remove", "name=tower", r#"ssh=["ssh-ed25519 AAAA"]"#],
        &["device.remove", "name=phone", "stolen=true"],
    ] {
        assert_eq!(
            home.run(words).json()["code"],
            json!("unsupported"),
            "{words:?}"
        );
    }

    // What the version before had and this one does not: no answer may come from an argument that
    // nobody looks at any more.
    for words in [
        &["fleet.remove", "name=tower", "force=true"][..],
        &["fleet.peers", "set=tower", "principal=owner"],
        &["fleet.join", "machine=tower", "allow_owner=true"],
        &[
            "term.share",
            "id=t1",
            "principal=owner",
            "mode=watch",
            "history=true",
        ],
        &["guest.invite", "name=anna", "term=build", "history=true"],
    ] {
        assert_eq!(
            home.run(words).json()["code"],
            json!("invalid_args"),
            "{words:?}"
        );
    }
    // A key that is none is named before anything is asked.
    let short = home.run(&["fleet.block", "key=0101"]);
    assert_eq!(short.json()["code"], json!("invalid_args"));
}

#[test]
fn commands_that_are_not_tools_are_listed_explained_and_say_that_they_cannot_yet() {
    let home = Home::new();
    let summary = home.run(&["--help"]);
    assert_eq!(summary.code, 0, "{}", summary.stderr);
    // Whether a person starts it, and whether its output belongs to another program, which must not
    // find our words in it.
    for (words, listed, aside) in [
        ("node status", true, false),
        ("relay", true, false),
        ("term tower", true, false),
        ("exec tower -- true --help", true, true),
        ("connect tower", true, true),
        ("ssh-config", true, false),
        ("fwd list", true, false),
        ("service list", true, false),
        ("proxy", true, false),
        ("web", true, false),
        ("guest list", true, false),
        ("join", true, false),
        ("sign", true, false),
        ("sftp --as owner", false, true),
        ("guard", false, true),
        ("hold holder", false, true),
    ] {
        let line: Vec<&str> = words.split(' ').collect();
        let name = line[0];
        assert_eq!(
            summary.stdout.contains(&format!("\n  legion {name} ")),
            listed,
            "{name}"
        );
        for asked in [vec!["help", name], vec![name, "--help"]] {
            let help = home.run(&asked);
            assert_eq!(help.code, 0, "{asked:?}: {}", help.stderr);
            assert!(
                help.stdout.starts_with("Usage:")
                    && help.stdout.contains(&format!("legion {name}")),
                "{asked:?}: {}",
                help.stdout
            );
        }
        let run = home.run(&line);
        assert_eq!(run.code, 1, "{words}: {}", run.stderr);
        if aside {
            assert_eq!(run.stdout, "", "{words}");
            assert!(run.stderr.contains("yet"), "{words}: {}", run.stderr);
        } else {
            assert_eq!(run.json()["code"], json!("unsupported"), "{words}");
        }
    }
    for wrong in ["node", "node fly", "hold", "hold --help-me", "bridge"] {
        let run = home.run(&wrong.split(' ').collect::<Vec<_>>());
        assert_eq!(run.code, 2, "{wrong}: {}", run.stderr);
        assert_eq!(run.stdout, "", "{wrong}");
    }
}

#[test]
fn sys_and_doctor_new_args_fields_tool_count_and_legacy_call_shapes() {
    use std::time::{Duration, Instant};

    let home = Home::new();

    // Built-in tool count stays at 117 (excluding test.* fixtures built under testing feature).
    let tools = home.run(&["tools", "--json"]);
    assert_eq!(tools.code, 0, "{}", tools.stderr);
    let builtin_count = tools.json()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|spec| !spec["name"].as_str().unwrap().starts_with("test."))
        .count();
    assert_eq!(builtin_count, 117, "built-in tool count must stay at 117");
    // tools.md is generated and checked. This one is written by hand.
    let readme = include_str!("../../../docs/legion/README.md");
    assert!(
        readme.contains(&format!("({builtin_count} tools across 21 families,")),
        "docs/legion/README.md names another number of tools"
    );

    // Old call shape: `sys.info` with no args returns the full shape as before.
    let full_info = home.run(&["sys.info"]);
    assert_eq!(full_info.code, 0, "{}", full_info.stderr);
    let full_json = full_info.json();
    for key in ["node", "os", "uptime_s", "cpu", "memory", "disks", "gpus"] {
        assert!(full_json.get(key).is_some(), "missing {key} in {full_json}");
    }

    // New arg: `sys.info parts=["memory","os"]` returns only requested parts plus always-present fields.
    let partial_info = home.run(&["sys.info", r#"parts=["memory","os"]"#]);
    assert_eq!(partial_info.code, 0, "{}", partial_info.stderr);
    let partial_json = partial_info.json();
    assert!(partial_json["node"].is_string());
    assert!(partial_json["uptime_s"].is_u64());
    assert!(partial_json.get("os").is_some());
    assert!(partial_json.get("memory").is_some());
    for omitted in ["cpu", "disks", "gpus", "sensors", "battery"] {
        assert!(
            partial_json.get(omitted).is_none(),
            "unexpected {omitted} in {partial_json}"
        );
    }

    // Unknown part name is rejected with invalid_args naming valid parts.
    let bad_part = home.run(&["sys.info", r#"parts=["bogus"]"#]);
    assert_eq!(bad_part.code, 1);
    let bad_json = bad_part.json();
    assert_eq!(bad_json["code"], json!("invalid_args"));
    assert!(bad_json["message"].as_str().unwrap().contains("sensors"));

    // Old call shape: `sys.procs` keeps its shape and adds optional `protected` on self.
    let procs = home.run(&["sys.procs", "limit=5"]);
    assert_eq!(procs.code, 0, "{}", procs.stderr);
    let procs_json = procs.json();
    assert!(procs_json["procs"].is_array());
    assert!(procs_json["total"].is_u64());
    assert!(procs_json["truncated"].is_boolean());

    let self_procs = home.run(&["sys.procs", "filter=legion", "limit=50"]);
    assert_eq!(self_procs.code, 0, "{}", self_procs.stderr);
    let self_rows = self_procs.json()["procs"].as_array().unwrap().clone();
    assert!(
        self_rows
            .iter()
            .any(|row| row.get("self") == Some(&json!(true)) && row["protected"] == json!("self")),
        "expected self process to carry self=true and protected=\"self\": {self_rows:?}"
    );

    // Old call shape: `meta.doctor quick=true` keeps ok/node/checks and adds now/legion/ids/groups.
    let quick_doc = home.run(&["meta.doctor", "quick=true"]);
    assert_eq!(quick_doc.code, 0, "{}", quick_doc.stderr);
    let quick_json = quick_doc.json();
    assert!(quick_json["ok"].is_boolean());
    assert!(quick_json["node"].is_string());
    assert!(quick_json["now"].as_str().unwrap().ends_with('Z'));
    assert_eq!(quick_json["legion"]["version"], json!(legion_core::VERSION));
    assert!(quick_json["legion"]["sequence"].is_u64());
    assert!(quick_json["legion"]["install"].is_string());
    let quick_checks = quick_json["checks"].as_array().unwrap();
    assert!(
        quick_checks
            .iter()
            .all(|c| c["id"].is_string() && c["group"].is_string() && c["name"].is_string())
    );

    // New arg: `meta.doctor only=health` runs only health checks, stays well under fleet-ping
    // timeout even on slow debug CI runners, and matches stream sealed-session capabilities.
    let started = Instant::now();
    let health_doc = home.run(&["meta.doctor", "only=health"]);
    let elapsed = started.elapsed();
    assert_eq!(health_doc.code, 0, "{}", health_doc.stderr);
    assert!(
        elapsed < Duration::from_secs(10),
        "meta.doctor only=health took {elapsed:?}, exceeding 10 s CI ceiling"
    );
    let health_json = health_doc.json();
    let health_checks = health_json["checks"].as_array().unwrap();
    assert!(
        health_checks.iter().all(|c| c["group"] == json!("health")),
        "{health_checks:?}"
    );
    let seal = health_checks
        .iter()
        .find(|c| c["id"] == json!("seal"))
        .expect("missing seal check");
    let stream_has_seal = legion_net::stream::STREAM_CAPABILITIES
        .contains(&legion_net::stream::CAP_STREAM_TUNNEL)
        && legion_net::stream::STREAM_CAPABILITIES
            .contains(&legion_net::stream::CAP_STREAM_RELAY_TUNNEL);
    assert_eq!(seal["data"]["supported"], json!(stream_has_seal));

    // New arg: `meta.doctor only=setup` runs only setup checks.
    let setup_doc = home.run(&["meta.doctor", "only=setup"]);
    assert_eq!(setup_doc.code, 0, "{}", setup_doc.stderr);
    let setup_checks = setup_doc.json()["checks"].as_array().unwrap().clone();
    assert!(
        setup_checks.iter().all(|c| c["group"] == json!("setup")),
        "{setup_checks:?}"
    );

    // Invalid `only` is refused with invalid_args.
    let bad_only = home.run(&["meta.doctor", "only=fleet"]);
    assert_eq!(bad_only.code, 1);
    assert_eq!(bad_only.json()["code"], json!("invalid_args"));
}
