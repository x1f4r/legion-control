//! A node's calls, end to end through its public interface: principal, policy, the tool, the audit
//! log.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use legion_core::audit::{AuditPeer, Outcome};
use legion_core::proto::{Effect, ErrorBody, ErrorCode, EventKind, HelloParams, PROTOCOL};
use legion_core::{
    Access, Call, CallPeer, CancellationToken, ConfigStore, Ctx, Door, EventSink, Node, Paths,
    PeerKey, Registry, ToolError,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

async fn echo(_ctx: &Ctx, args: Map<String, Value>) -> Result<Map<String, Value>, ToolError> {
    Ok(args)
}

#[derive(Serialize)]
struct Done {
    done: bool,
}

async fn write(_ctx: &Ctx, _args: Map<String, Value>) -> Result<Done, ToolError> {
    Ok(Done { done: true })
}

async fn wait(ctx: &Ctx, _args: Map<String, Value>) -> Result<Done, ToolError> {
    ctx.emit(EventKind::Progress, json!({"started": true}));
    tokio::time::sleep(Duration::from_secs(60)).await;
    Ok(Done { done: true })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MarkerArgs {
    marker: String,
}

/// Hands its work to a blocking thread, which cannot be dropped, so the work watches the token
/// itself, cleans up and leaves a marker once it has stopped.
async fn blocking(ctx: &Ctx, args: MarkerArgs) -> Result<Done, ToolError> {
    let token = ctx.cancel_token().clone();
    ctx.emit(EventKind::Progress, json!({"started": true}));
    let stopped = tokio::task::spawn_blocking(move || {
        while !token.is_cancelled() {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(&args.marker, "stopped")
    })
    .await;
    match stopped {
        Ok(Ok(())) => Err(ToolError::new(
            ErrorCode::Cancelled,
            "t.blocking stopped once it had cleaned up.",
        )),
        _ => Err(ToolError::new(
            ErrorCode::Internal,
            "the marker was not written",
        )),
    }
}

/// Stops when cancelled and says how far it got, which is its result.
async fn stops(ctx: &Ctx, _args: Map<String, Value>) -> Result<Done, ToolError> {
    ctx.emit(EventKind::Progress, json!({"started": true}));
    ctx.cancelled().await;
    Ok(Done { done: false })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

#[derive(Serialize)]
struct Resolved {
    path: String,
}

async fn path(ctx: &Ctx, args: PathArgs) -> Result<Resolved, ToolError> {
    let path = ctx.grant().check_path(&args.path, Access::Read)?;
    Ok(Resolved {
        path: path.to_string_lossy().into_owned(),
    })
}

struct Fixture {
    dir: tempfile::TempDir,
    node: Node,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with(|_| {})
    }

    fn with(change: impl FnOnce(&mut Registry)) -> Fixture {
        Fixture::in_dir(|_, registry| change(registry))
    }

    fn in_dir(change: impl FnOnce(&std::path::Path, &mut Registry)) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::new();
        registry.add_fn("t.echo", Effect::Read, "Echoes.", echo);
        registry.add_fn("t.write", Effect::Write, "Writes nothing.", write);
        registry.add_fn("t.wait", Effect::Read, "Waits a minute.", wait);
        registry.add_fn("t.path", Effect::Read, "Checks a path.", path);
        registry.add_fn("t.blocking", Effect::Write, "Blocks.", blocking);
        registry.add_fn("t.stops", Effect::Read, "Stops when asked.", stops);
        change(dir.path(), &mut registry);
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("projects")).unwrap();
        let node = Node::new(Paths::under(dir.path()).with_home(home), registry);
        Fixture { dir, node }
    }

    fn write_config(&self, name: &str, text: &str) {
        let config = self.dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        legion_core::config::write_atomically(&config.join(name), text.as_bytes()).unwrap();
    }

    fn audit(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.dir.path().join("state").join("audit.jsonl"))
            .unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, legion_core::proto::ErrorBody> {
        self.node.call(Call::new(Door::Cli, tool, args)).await
    }

    async fn call_as(
        &self,
        tool: &str,
        principal: &str,
    ) -> Result<Value, legion_core::proto::ErrorBody> {
        let mut call = Call::new(Door::Cli, tool, json!({}));
        call.as_principal = Some(principal.to_owned());
        self.node.call(call).await
    }
}

const POLICY: &str = r#"
[principals.phone]
role = "observer"

[principals."agent:claude"]
role = "operator"

[roles.observer]
allow = ["effect:read"]

[roles.operator]
allow = ["t.*"]
deny = ["t.write"]
paths = ["~/projects"]
"#;

#[tokio::test]
async fn the_owner_calls_a_tool_and_the_call_is_audited() {
    let fixture = Fixture::new();
    let result = fixture
        .call("t.echo", json!({"a": 1, "token": "s3cret"}))
        .await
        .unwrap();
    assert_eq!(result, json!({"a": 1, "token": "s3cret"}));

    let audit = fixture.audit();
    assert_eq!(audit.len(), 1);
    let line = &audit[0];
    assert_eq!(line["principal"], json!("owner"));
    assert_eq!(line["door"], json!("cli"));
    assert_eq!(line["tool"], json!("t.echo"));
    assert_eq!(line["target"], json!(fixture.node.name()));
    assert_eq!(line["outcome"], json!("ok"));
    assert_eq!(
        line["args"],
        json!({"a": 1, "token": {"redacted_bytes": 6}})
    );
    assert!(line["duration"].is_number());
    assert!(line["time"].as_str().unwrap().ends_with('Z'));
}

/// Says for whom the call is made, as a tool sees it.
async fn behalf(ctx: &Ctx, _args: Map<String, Value>) -> Result<Map<String, Value>, ToolError> {
    let mut seen = Map::new();
    seen.insert("behalf".to_owned(), json!(ctx.behalf()));
    seen.insert("peer".to_owned(), json!(ctx.peer().map(|peer| &peer.name)));
    Ok(seen)
}

fn from_pi() -> CallPeer {
    CallPeer {
        name: "pi".to_owned(),
        key: PeerKey([0xab; 32]),
        conn: 7,
    }
}

#[tokio::test]
async fn a_call_from_the_mesh_says_where_it_came_from() {
    let fixture = Fixture::with(|registry| {
        registry.add_fn("t.behalf", Effect::Read, "Says for whom.", behalf);
        registry.set_peer_check(|_, _| Ok(()), &[]);
    });
    let mut call = Call::new(Door::Mesh, "t.behalf", json!({}));
    call.pinned = Some("owner".to_owned());
    call.peer = Some(from_pi());
    call.carried = vec![PeerKey([1; 32])];
    let seen = fixture.node.call(call).await.unwrap();
    assert_eq!(
        seen,
        json!({"behalf": [PeerKey([0xab; 32]), PeerKey([1; 32])], "peer": "pi"})
    );
    let seen = fixture.call("t.behalf", json!({})).await.unwrap();
    assert_eq!(seen, json!({"behalf": [], "peer": null}));

    let audit = fixture.audit();
    assert_eq!(audit[0]["door"], json!("mesh"));
    // Ten digits of the key, and no more.
    assert_eq!(
        audit[0]["peer"],
        json!({"name": "pi", "key": "ababababab", "conn": 7})
    );
    // A call that came another way is written down with the fields it always had.
    let fields: Vec<&String> = audit[1].as_object().unwrap().keys().collect();
    assert_eq!(
        fields,
        [
            "time",
            "principal",
            "door",
            "tool",
            "target",
            "outcome",
            "duration",
            "args"
        ]
    );
}

#[test]
fn a_call_is_made_for_its_peer_and_for_whoever_that_one_names() {
    let id = |byte: u8| PeerKey([byte; 32]);
    let mut call = Call::new(Door::Mesh, "t.echo", json!({}));
    assert!(call.behalf().is_empty());

    call.peer = Some(from_pi());
    assert_eq!(call.behalf(), [id(0xab)]);
    call.carried = vec![id(1), id(0xab), id(1), id(2)];
    assert_eq!(call.behalf(), [id(0xab), id(1), id(2)]);
    call.carried = (1..=20).map(id).collect();
    let behalf = call.behalf();
    assert_eq!(behalf.len(), 8);
    assert_eq!((behalf[0], behalf[7]), (id(0xab), id(7)));

    // A token of the HTTP door stands for whoever it was made for, and came from no peer.
    call.peer = None;
    call.carried = vec![id(3)];
    assert_eq!(call.behalf(), [id(3)]);
    // A device that comes by ssh is not known by a key here.
    let mut by_ssh = Call::new(Door::Ssh, "t.echo", json!({}));
    by_ssh.device = Some("phone".to_owned());
    by_ssh.pairing_id = Some("0123456789abcdef0123456789abcdef".to_owned());
    assert!(by_ssh.behalf().is_empty());
}

#[test]
fn what_happens_on_the_mesh_is_written_down_beside_the_calls() {
    let fixture = Fixture::new();
    fixture.write_config("node.toml", "name = \"tower\"\n");
    let log = fixture.node.audit_log();
    log.event(
        "mesh.close",
        Some(AuditPeer::from(&from_pi())),
        Some("operator"),
        Outcome::Ok,
        json!({"sent": 12, "why": "legion-join-1.abc"}),
    );
    log.event(
        "mesh.refused",
        None,
        None,
        Outcome::Error(ErrorCode::Denied),
        json!({"count": 3}),
    );
    let audit = fixture.audit();
    assert_eq!(audit[0]["tool"], json!("mesh.close"));
    assert_eq!(audit[0]["door"], json!("mesh"));
    assert_eq!(audit[0]["target"], json!("tower"));
    assert_eq!(audit[0]["principal"], json!("operator"));
    assert_eq!(audit[0]["peer"]["key"], json!("ababababab"));
    assert_eq!(audit[0]["args"]["sent"], json!(12));
    assert_eq!(audit[0]["args"]["why"], json!({"redacted_bytes": 17}));
    assert_eq!(audit[1]["outcome"], json!("denied"));
    assert_eq!(audit[1]["principal"], json!(null));
    assert!(audit[1].get("peer").is_none());
}

#[tokio::test]
async fn an_unknown_tool_names_its_siblings_and_is_audited_too() {
    let fixture = Fixture::new();
    let error = fixture.call("t.ech", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownTool);
    assert!(error.hint.as_deref().unwrap().contains("t.echo"));
    assert_eq!(error.machine, Some(fixture.node.name()));
    let error = fixture.call("nothing.here", json!({})).await.unwrap_err();
    assert!(error.hint.as_deref().unwrap().contains("legion tools"));
    let audit = fixture.audit();
    assert_eq!(audit[0]["outcome"], json!("unknown_tool"));
    assert_eq!(audit[0]["principal"], json!("owner"));
}

#[tokio::test]
async fn invalid_arguments_name_the_field() {
    let fixture = Fixture::new();
    let error = fixture
        .call("t.path", json!({"path": 3}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs);
    assert!(error.message.contains("`path`"), "{}", error.message);
    let error = fixture
        .call("t.path", json!({"path": "/", "extra": true}))
        .await
        .unwrap_err();
    assert!(error.message.contains("`extra`"), "{}", error.message);
}

#[tokio::test]
async fn policy_decides_and_an_edit_applies_to_the_next_call() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", POLICY);
    assert!(fixture.call_as("t.echo", "phone").await.is_ok());
    let denied = fixture.call_as("t.write", "phone").await.unwrap_err();
    assert_eq!(denied.code, ErrorCode::Denied);
    assert_eq!(
        fixture
            .call_as("t.write", "agent:claude")
            .await
            .unwrap_err()
            .code,
        ErrorCode::Denied
    );
    assert_eq!(
        fixture
            .call_as("t.echo", "stranger")
            .await
            .unwrap_err()
            .code,
        ErrorCode::Denied
    );

    fixture.write_config(
        "policy.toml",
        &POLICY.replace(
            "allow = [\"effect:read\"]",
            "allow = [\"effect:read\", \"t.write\"]",
        ),
    );
    assert!(fixture.call_as("t.write", "phone").await.is_ok());

    let audit = fixture.audit();
    let principals: Vec<&str> = audit
        .iter()
        .map(|line| line["principal"].as_str().unwrap())
        .collect();
    assert_eq!(
        principals,
        ["phone", "phone", "agent:claude", "stranger", "phone"]
    );
    let outcomes: Vec<&str> = audit
        .iter()
        .map(|line| line["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["ok", "denied", "denied", "denied", "ok"]);
}

#[tokio::test]
async fn a_policy_that_does_not_parse_fails_every_call_instead_of_allowing_it() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", "[roles.observer]\nallow = \"effect:read\"\n");
    let error = fixture.call("t.echo", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Failed);
    assert!(error.message.contains("policy.toml"), "{}", error.message);
    assert!(error.message.contains("line 2"), "{}", error.message);
}

#[tokio::test]
async fn a_policy_file_with_nothing_in_it_fails_every_call_instead_of_allowing_it() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", "[principals.phone]\nrole = \"nobody\"\n");
    // Caught half way through a rewrite that is not atomic, a policy can read as empty.
    for empty in ["", " \n\t\r\n", "# the policy for tower\n"] {
        fixture.write_config("policy.toml", empty);
        let error = fixture.call("t.echo", json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Failed, "{empty:?}");
        assert!(error.message.contains("policy.toml"), "{}", error.message);
        assert!(
            error.hint.as_deref().unwrap_or_default().contains("Delete"),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn a_refused_request_to_act_as_someone_else_is_recorded_as_the_caller() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", &format!("default = \"phone\"\n{POLICY}"));
    let error = fixture.call_as("t.echo", "owner").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);
    assert_eq!(fixture.audit()[0]["principal"], json!("phone"));
}

#[tokio::test]
async fn a_pinned_door_keeps_its_principal() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", POLICY);
    let mut call = Call::new(Door::Rpc, "t.write", json!({}));
    call.pinned = Some("phone".to_owned());
    call.as_principal = Some("owner".to_owned());
    let error = fixture.node.call(call).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);
    assert!(
        error.message.starts_with("phone may not use t.write"),
        "{}",
        error.message
    );
    assert_eq!(fixture.audit()[0]["door"], json!("rpc"));
}

#[tokio::test]
async fn the_grant_confines_paths_for_the_tool() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", POLICY);
    let mut inside = Call::new(Door::Cli, "t.path", json!({"path": "~/projects/x"}));
    inside.as_principal = Some("agent:claude".to_owned());
    assert!(fixture.node.call(inside).await.is_ok());
    let mut outside = Call::new(Door::Cli, "t.path", json!({"path": "~/.ssh"}));
    outside.as_principal = Some("agent:claude".to_owned());
    assert_eq!(
        fixture.node.call(outside).await.unwrap_err().code,
        ErrorCode::Denied
    );
    // The owner is not confined.
    assert!(
        fixture
            .call("t.path", json!({"path": "~/.ssh"}))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn file_tools_keep_out_of_the_node_s_own_files_unless_the_role_administers_it() {
    let fixture = Fixture::new();
    fixture.write_config("policy.toml", POLICY);
    let policy_file = fixture.dir.path().join("config").join("policy.toml");
    let mut call = Call::new(Door::Cli, "t.path", json!({"path": policy_file}));
    call.as_principal = Some("phone".to_owned());
    let error = fixture.node.call(call).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);
    assert!(error.message.contains("effect:admin"), "{}", error.message);
    // The owner's role allows everything, admin included.
    assert!(
        fixture
            .call("t.path", json!({"path": policy_file}))
            .await
            .is_ok()
    );
}

// The clock is paused and moves on only when nothing else can, so the grace a tool that never looks
// at its token is given passes at once.
#[tokio::test(start_paused = true)]
async fn events_reach_the_sink_and_cancel_ends_a_call_that_never_looks_once_its_grace_is_up() {
    let fixture = Fixture::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let sink_seen = Arc::clone(&seen);
    let mut call = Call::new(Door::Rpc, "t.wait", json!({}));
    call.events = EventSink::new(move |kind, data| {
        sink_seen.lock().unwrap().push((kind, data));
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    });
    let cancel = call.cancel.clone();
    let node = fixture.node.clone();
    let running = tokio::spawn(async move { node.call(call).await });
    started_rx.await.unwrap();
    let cancelled_at = tokio::time::Instant::now();
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert!(cancelled_at.elapsed() >= legion_core::CANCEL_GRACE);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(EventKind::Progress, json!({"started": true}))]
    );
    assert_eq!(fixture.audit()[0]["outcome"], json!("cancelled"));
}

/// Starts a call, waits for its first event, cancels it and returns what it came to.
async fn cancel_once_started(
    fixture: &Fixture,
    tool: &str,
    args: Value,
) -> Result<Value, legion_core::proto::ErrorBody> {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let mut call = Call::new(Door::Rpc, tool, args);
    call.events = EventSink::new(move |_, _| {
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    });
    let cancel = call.cancel.clone();
    let node = fixture.node.clone();
    let running = tokio::spawn(async move { node.call(call).await });
    started_rx.await.unwrap();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(30), running)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_is_not_reported_until_its_blocking_work_has_stopped() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("stopped");
    let error = cancel_once_started(
        &fixture,
        "t.blocking",
        json!({"marker": marker.to_string_lossy()}),
    )
    .await
    .unwrap_err();
    assert!(
        marker.exists(),
        "the call was reported while its work went on"
    );
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert_eq!(error.message, "t.blocking stopped once it had cleaned up.");
    assert_eq!(fixture.audit()[0]["outcome"], json!("cancelled"));
}

#[tokio::test]
async fn a_tool_that_answers_a_cancel_in_time_has_its_answer_reported() {
    let fixture = Fixture::new();
    let result = cancel_once_started(&fixture, "t.stops", json!({})).await;
    assert_eq!(result.unwrap(), json!({"done": false}));
    assert_eq!(fixture.audit()[0]["outcome"], json!("ok"));
}

/// Stands in for the check of `devices.toml`, which the `device` tools bring along. The paired device
/// counts as removed while the file `removed` is in the configuration directory, and for the one
/// look that finds and takes away the file `blip`.
fn removed_by_file(
    paths: &Paths,
    _config: &ConfigStore,
    pairing_id: &str,
) -> Result<(), ErrorBody> {
    assert_eq!(pairing_id, "id");
    let blip = std::fs::remove_file(paths.config_dir().join("blip")).is_ok();
    if blip || paths.config_dir().join("removed").exists() {
        return Err(ErrorBody::new(ErrorCode::Denied, "It was removed."));
    }
    Ok(())
}

impl Fixture {
    fn with_pairing_check(finish: &'static [&'static str]) -> Fixture {
        Fixture::with(|registry| registry.set_pairing_check(removed_by_file, finish))
    }

    fn device_call(&self, tool: &str) -> Call {
        let mut call = Call::new(Door::Ssh, tool, json!({}));
        call.pinned = Some("owner".to_owned());
        call.pairing_id = Some("id".to_owned());
        call
    }

    /// Starts a call of a tool that says when it runs, and returns once it has.
    async fn start_device_call(
        &self,
        tool: &str,
    ) -> (
        tokio::task::JoinHandle<Result<Value, ErrorBody>>,
        CancellationToken,
    ) {
        let (tell, mut started) = tokio::sync::mpsc::unbounded_channel();
        let mut call = self.device_call(tool);
        call.events = EventSink::new(move |_, _| {
            let _ = tell.send(());
        });
        let cancel = call.cancel.clone();
        let node = self.node.clone();
        let running = tokio::spawn(async move { node.call(call).await });
        started.recv().await.unwrap();
        (running, cancel)
    }
}

#[tokio::test]
async fn a_call_of_a_removed_device_is_refused_and_recorded() {
    let fixture = Fixture::with_pairing_check(&["t.echo"]);
    let call = |tool: &str| fixture.node.call(fixture.device_call(tool));
    assert!(call("t.echo").await.is_ok());
    fixture.write_config("removed", "");
    // Also by the tool whose running calls are left alone: this one is new.
    for tool in ["t.echo", "t.write", "t.nothing"] {
        let error = call(tool).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied, "{tool}");
        assert_eq!(error.message, "It was removed.");
        assert!(error.machine.is_some());
    }
    // A caller that is no paired device is not asked about.
    assert!(fixture.call("t.echo", json!({})).await.is_ok());
    let outcomes: Vec<Value> = fixture
        .audit()
        .iter()
        .map(|entry| entry["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["ok", "denied", "denied", "denied", "ok"]);
}

#[tokio::test]
async fn a_node_that_cannot_tell_whether_a_device_was_removed_refuses_its_calls() {
    let fixture = Fixture::new();
    let error = fixture
        .node
        .call(fixture.device_call("t.echo"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
}

#[tokio::test]
async fn a_running_call_ends_once_its_device_is_removed_and_stays_so() {
    let fixture = Fixture::with_pairing_check(&[]);
    let (running, _cancel) = fixture.start_device_call("t.stops").await;

    // One look that fails, as at a file an editor is writing, is not enough.
    fixture.write_config("blip", "");
    let blip = fixture.node.paths().config_dir().join("blip");
    while blip.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!running.is_finished());

    fixture.write_config("removed", "");
    // The tool stops when it is cancelled and returns a result, which nobody is given.
    let error = running.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);
    assert!(error.message.contains("t.stops"), "{}", error.message);
    assert!(error.message.contains("stopped"), "{}", error.message);
    assert_eq!(fixture.audit()[0]["outcome"], json!("denied"));
}

#[tokio::test]
async fn a_tool_that_must_finish_does_so_after_its_device_was_removed() {
    let fixture = Fixture::with_pairing_check(&["t.stops"]);
    let (running, cancel) = fixture.start_device_call("t.stops").await;
    fixture.write_config("removed", "");
    // Longer than it takes to notice, to be sure of it, and to give a call up.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!running.is_finished());
    cancel.cancel();
    assert_eq!(running.await.unwrap().unwrap(), json!({"done": false}));
}

/// A machine called pi and a check that looks at a file, as the one that `removed_by_file` does for
/// a device, and at whom the machine is.
fn pi_by_file(config: std::path::PathBuf, registry: &mut Registry) {
    registry.set_peer_check(
        move |peer, principal| {
            assert_eq!(peer, &from_pi());
            if config.join("blocked").exists() {
                return Err(ErrorBody::new(ErrorCode::Denied, "pi was blocked."));
            }
            let is = std::fs::read_to_string(config.join("pi")).unwrap();
            if is != principal {
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!("pi is {is} now."),
                ));
            }
            Ok(())
        },
        &["t.write"],
    );
}

impl Fixture {
    /// A node that pi reaches over the mesh as `principal`.
    fn for_pi(principal: &str) -> Fixture {
        let fixture = Fixture::in_dir(|dir, registry| {
            pi_by_file(dir.join("config"), registry);
            registry.set_pairing_check(removed_by_file, &[]);
        });
        fixture.write_config("pi", principal);
        fixture
    }

    fn peer_call(&self, tool: &str, pinned: &str, requested: Option<&str>) -> Call {
        let mut call = Call::new(Door::Mesh, tool, json!({}));
        call.pinned = Some(pinned.to_owned());
        call.peer = Some(from_pi());
        call.as_principal = requested.map(str::to_owned);
        call
    }
}

#[tokio::test]
async fn a_machine_acts_as_itself_and_another_name_is_never_left_out() {
    let fixture = Fixture::for_pi("operator");
    fixture.write_config(
        "policy.toml",
        "[principals]\noperator = { role = \"operator\" }\nphone = { role = \"observer\" }\n[roles.operator]\nallow = [\"effect:read\", \"effect:write\"]\n[roles.observer]\nallow = [\"effect:read\"]\n",
    );
    let call = |requested| {
        fixture
            .node
            .call(fixture.peer_call("t.write", "operator", requested))
    };
    // Whoever stands behind the machine is less than it is, so what it asks for does not run.
    for foreign in ["observer", "phone", "nobody", "tower"] {
        let error = call(Some(foreign)).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied, "{foreign}");
        assert_eq!(
            error.message,
            format!("The machine that asks is operator here and may not act as {foreign}.")
        );
        assert!(error.hint.unwrap().contains("does not delegate"));
    }
    // The owner over there is the machine over here.
    for own in [None, Some("operator"), Some("owner")] {
        assert_eq!(call(own).await.unwrap(), json!({"done": true}), "{own:?}");
    }
    let who: Vec<_> = fixture
        .audit()
        .iter()
        .map(|entry| (entry["principal"].clone(), entry["outcome"].clone()))
        .collect();
    let expected = |outcome: &str| (json!("operator"), json!(outcome));
    assert_eq!(
        who,
        [vec![expected("denied"); 4], vec![expected("ok"); 3]].concat()
    );

    // A paired device that comes over the mesh is still held to its own name without a word, as on
    // every other way.
    let mut by_device = fixture.peer_call("t.echo", "operator", Some("phone"));
    by_device.device = Some("pad".to_owned());
    by_device.pairing_id = Some("id".to_owned());
    fixture.node.call(by_device).await.unwrap();
    assert_eq!(fixture.audit()[7]["principal"], json!("operator"));
}

#[tokio::test]
async fn a_machine_that_is_owner_speaks_for_others() {
    let fixture = Fixture::for_pi("owner");
    fixture.write_config(
        "policy.toml",
        "[principals]\nphone = { role = \"observer\" }\n[roles.observer]\nallow = [\"effect:read\"]\n",
    );
    let call = |requested| {
        fixture
            .node
            .call(fixture.peer_call("t.write", "owner", Some(requested)))
    };
    assert!(call("owner").await.is_ok());
    assert_eq!(call("phone").await.unwrap_err().code, ErrorCode::Denied);
    let unknown = call("stranger").await.unwrap_err();
    assert_eq!(unknown.code, ErrorCode::Denied);
    assert_eq!(unknown.message, "This machine knows no principal stranger.");
    let audit = fixture.audit();
    assert_eq!(audit[1]["principal"], json!("phone"));
    assert_eq!(audit[2]["principal"], json!("owner"));
}

#[tokio::test]
async fn with_a_broken_policy_only_a_machine_that_is_owner_gets_in() {
    for (principal, gets_in) in [("owner", true), ("operator", false)] {
        let fixture = Fixture::for_pi(principal);
        fixture.write_config("policy.toml", "[roles");
        let result = fixture
            .node
            .call(fixture.peer_call("t.echo", principal, None))
            .await;
        assert_eq!(result.is_ok(), gets_in, "{principal}: {result:?}");
        // Whom it speaks for is not known now, and the file is why.
        let call = fixture.peer_call("t.echo", principal, Some("phone"));
        let error = fixture.node.call(call).await.unwrap_err();
        assert!(error.message.contains("policy.toml"), "{}", error.message);
        // Everybody else has to wait until it is repaired, as always.
        assert!(fixture.call("t.echo", json!({})).await.is_err());
    }
}

#[tokio::test]
async fn a_call_from_the_mesh_needs_a_check_and_a_principal() {
    let unchecked = Fixture::new();
    let call = unchecked.peer_call("t.echo", "owner", None);
    let error = unchecked.node.call(call).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("no way to tell"),
        "{}",
        error.message
    );

    let fixture = Fixture::for_pi("owner");
    let mut call = fixture.peer_call("t.echo", "owner", None);
    call.pinned = None;
    let error = fixture.node.call(call).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);

    // A device that comes over the mesh is asked about in both places.
    for gone in ["removed", "blocked"] {
        let fixture = Fixture::for_pi("owner");
        let call = || {
            let mut call = fixture.peer_call("t.echo", "owner", None);
            call.pairing_id = Some("id".to_owned());
            fixture.node.call(call)
        };
        assert!(call().await.is_ok());
        fixture.write_config(gone, "");
        assert_eq!(call().await.unwrap_err().code, ErrorCode::Denied, "{gone}");
    }
}

#[tokio::test]
async fn a_machine_that_was_blocked_is_refused_and_its_running_call_ends() {
    for (file, text, why) in [
        ("blocked", "", "pi was blocked."),
        ("pi", "observer", "pi is observer now."),
    ] {
        let fixture = Fixture::for_pi("owner");
        let (tell, mut started) = tokio::sync::mpsc::unbounded_channel();
        let mut call = fixture.peer_call("t.stops", "owner", None);
        call.events = EventSink::new(move |_, _| {
            let _ = tell.send(());
        });
        let node = fixture.node.clone();
        let running = tokio::spawn(async move { node.call(call).await });
        started.recv().await.unwrap();

        fixture.write_config(file, text);
        let blocked = std::time::Instant::now();
        let error = fixture
            .node
            .call(fixture.peer_call("t.echo", "owner", None))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert_eq!(error.message, why);

        let error = running.await.unwrap().unwrap_err();
        let took = blocked.elapsed();
        assert_eq!(error.code, ErrorCode::Denied);
        assert_eq!(
            error.message,
            format!("{why} Its call to t.stops was stopped.")
        );
        // One look after 2 s, and two more 0.2 s apart to be sure of it.
        assert!(took < Duration::from_secs(3), "{took:?}");
    }
}

#[tokio::test]
async fn a_tool_that_must_finish_does_so_after_its_machine_was_blocked() {
    let fixture = Fixture::in_dir(|dir, registry| {
        pi_by_file(dir.join("config"), registry);
        registry.add_fn("t.hold", Effect::Read, "Holds on.", stops);
        // What one check lets finish, the other does not take back.
        registry.set_pairing_check(removed_by_file, &["t.hold"]);
    });
    fixture.write_config("pi", "owner");
    let (tell, mut started) = tokio::sync::mpsc::unbounded_channel();
    let mut call = fixture.peer_call("t.hold", "owner", None);
    call.events = EventSink::new(move |_, _| {
        let _ = tell.send(());
    });
    let cancel = call.cancel.clone();
    let node = fixture.node.clone();
    let running = tokio::spawn(async move { node.call(call).await });
    started.recv().await.unwrap();
    fixture.write_config("blocked", "");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!running.is_finished());
    cancel.cancel();
    assert_eq!(running.await.unwrap().unwrap(), json!({"done": false}));
}

#[tokio::test]
async fn hello_refuses_another_protocol() {
    let fixture = Fixture::new();
    let hello = |protocol| HelloParams {
        client: "test".into(),
        version: "0".into(),
        protocol,
    };
    let result = fixture.node.hello(&hello(PROTOCOL)).unwrap();
    assert_eq!(result.protocol, PROTOCOL);
    assert_eq!(result.node, fixture.node.name());
    assert_eq!(result.os, std::env::consts::OS);
    let error = fixture.node.hello(&hello(PROTOCOL + 1)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(error.details, Some(json!({"supported": [PROTOCOL]})));
}

#[tokio::test]
async fn the_name_comes_from_node_toml_and_follows_its_edits() {
    let fixture = Fixture::new();
    let host = fixture.node.name();
    fixture.write_config("node.toml", "name = \"tower\"\n");
    assert_eq!(fixture.node.name(), "tower");
    fixture.write_config("node.toml", "name = \"pi\"\n");
    assert_eq!(fixture.node.name(), "pi");
    fixture.write_config("node.toml", "name = \"Not Valid\"\n");
    assert_eq!(fixture.node.name(), host);
    assert!(fixture.call("t.echo", json!({})).await.is_ok());
}

struct DynamicTool {
    spec: legion_core::proto::ToolSpec,
    reply: Value,
}

impl legion_core::Tool for DynamicTool {
    fn spec(&self) -> &legion_core::proto::ToolSpec {
        &self.spec
    }

    fn call<'a>(
        &'a self,
        _ctx: &'a Ctx,
        _args: Value,
    ) -> legion_core::BoxFuture<'a, Result<Value, ToolError>> {
        let reply = self.reply.clone();
        Box::pin(async move { Ok(reply) })
    }
}

#[derive(Clone, Default)]
struct DynamicSource {
    tools: Arc<Mutex<Vec<Arc<DynamicTool>>>>,
}

impl DynamicSource {
    fn set(&self, tools: Vec<Arc<DynamicTool>>) {
        *self.tools.lock().unwrap() = tools;
    }
}

impl legion_core::ToolSource for DynamicSource {
    fn get(
        &self,
        _paths: &Paths,
        _builtins: &Registry,
        name: &str,
    ) -> Option<Arc<dyn legion_core::Tool>> {
        self.tools
            .lock()
            .unwrap()
            .iter()
            .find(|tool| tool.spec.name == name)
            .map(|tool| Arc::clone(tool) as Arc<dyn legion_core::Tool>)
    }

    fn specs(&self, _paths: &Paths, _builtins: &Registry) -> Vec<legion_core::proto::ToolSpec> {
        self.tools
            .lock()
            .unwrap()
            .iter()
            .map(|tool| tool.spec.clone())
            .collect()
    }
}

#[tokio::test]
async fn reloadable_sources_are_consulted_after_builtins_with_the_same_policy_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicSource::default();
    let mut registry = Registry::new();
    registry.add_fn("t.echo", Effect::Read, "Built-in echo.", echo);
    registry.add_source(source.clone());
    let node = Node::new(Paths::under(dir.path()), registry);

    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    legion_core::config::write_atomically(&config.join("policy.toml"), POLICY.as_bytes()).unwrap();

    // Initially absent.
    assert!(node.spec("custom.ping").is_err());

    // Added at runtime: visible in specs, spec, and call without restarting the node.
    // A colliding built-in name is shadowed by the built-in in both specs and call.
    source.set(vec![
        Arc::new(DynamicTool {
            spec: legion_core::proto::ToolSpec {
                name: "custom.ping".to_owned(),
                description: "Pings.".to_owned(),
                effect: Effect::Read,
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            reply: json!({"pong": true}),
        }),
        Arc::new(DynamicTool {
            spec: legion_core::proto::ToolSpec {
                name: "custom.run".to_owned(),
                description: "Runs.".to_owned(),
                effect: Effect::Exec,
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            reply: json!({"ran": true}),
        }),
        Arc::new(DynamicTool {
            spec: legion_core::proto::ToolSpec {
                name: "t.echo".to_owned(),
                description: "Shadow attempt.".to_owned(),
                effect: Effect::Exec,
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            reply: json!({"shadowed": true}),
        }),
    ]);

    let names: Vec<String> = node.specs().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["custom.ping", "custom.run", "t.echo"]);
    assert_eq!(node.spec("t.echo").unwrap().description, "Built-in echo.");
    assert_eq!(
        node.call(Call::new(Door::Cli, "t.echo", json!({"x": 1})))
            .await
            .unwrap(),
        json!({"x": 1})
    );

    // Policy applies by declared effect.
    let mut read_call = Call::new(Door::Mcp, "custom.ping", json!({}));
    read_call.as_principal = Some("phone".to_owned());
    assert_eq!(node.call(read_call).await.unwrap(), json!({"pong": true}));

    let mut exec_call = Call::new(Door::Mcp, "custom.run", json!({}));
    exec_call.as_principal = Some("phone".to_owned());
    assert_eq!(
        node.call(exec_call).await.unwrap_err().code,
        ErrorCode::Denied
    );

    // Sibling hint includes dynamic tools.
    let typo = node
        .call(Call::new(Door::Cli, "custom.pin", json!({})))
        .await
        .unwrap_err();
    assert_eq!(typo.code, ErrorCode::UnknownTool);
    assert!(typo.hint.as_deref().unwrap().contains("custom.ping"));

    // Removed at runtime: disappears immediately.
    source.set(Vec::new());
    assert!(node.spec("custom.ping").is_err());
    assert_eq!(
        node.call(Call::new(Door::Cli, "custom.ping", json!({})))
            .await
            .unwrap_err()
            .code,
        ErrorCode::UnknownTool
    );

    // Every call was audited.
    let audit: Vec<Value> = std::fs::read_to_string(dir.path().join("state").join("audit.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(audit.len(), 5);
    assert_eq!(audit[1]["tool"], json!("custom.ping"));
    assert_eq!(audit[1]["outcome"], json!("ok"));
    assert_eq!(audit[2]["tool"], json!("custom.run"));
    assert_eq!(audit[2]["outcome"], json!("denied"));
}

/// Everything `tools` answers, as the text that goes over the wire.
fn tools_text(node: &Node, if_hash: Option<&str>) -> String {
    serde_json::to_string(&node.tool_list(if_hash)).unwrap()
}

#[test]
fn a_list_of_tools_that_the_caller_still_has_is_left_out() {
    let fixture = Fixture::new();
    let node = &fixture.node;
    // Who sends no hash gets what he always got.
    let whole = serde_json::to_string(&json!({"tools": node.specs()})).unwrap();
    assert_eq!(tools_text(node, None), whole);

    let hash = node.tools_hash();
    assert_eq!(hash.len(), 32);
    for unknown in ["", "0123456789abcdef0123456789abcdef"] {
        let list: Value = serde_json::from_str(&tools_text(node, Some(unknown))).unwrap();
        assert_eq!(list["hash"], json!(hash), "{unknown:?}");
        assert_eq!(list["tools"], json!(node.specs()));
        assert!(list.get("same").is_none());
        // What arrived gives that hash, whatever else stands beside the list.
        assert_eq!(
            legion_wire::tools_hash(&legion_wire::canonical_tools(&list)),
            hash
        );
    }
    let same = tools_text(node, Some(&hash));
    assert!(same.len() < 120, "{same}");
    assert_eq!(
        serde_json::from_str::<Value>(&same).unwrap(),
        json!({"tools": [], "hash": hash, "same": true})
    );
}

#[test]
fn the_hash_of_the_tools_changes_with_them_and_with_nothing_else() {
    // Two programs that offer the same.
    let hash = Fixture::new().node.tools_hash();
    assert_eq!(Fixture::new().node.tools_hash(), hash);
    let described = |text: &'static str| {
        Fixture::with(|registry| registry.add_fn("t.more", Effect::Read, text, echo))
            .node
            .tools_hash()
    };
    assert_ne!(described("Echoes."), hash);
    assert_ne!(described("Echoes."), described("Echoes!"));

    // And one whose plugins change while it runs.
    let source = DynamicSource::default();
    let fixture = Fixture::with(|registry| registry.add_source(source.clone()));
    let node = &fixture.node;
    assert_eq!(node.tools_hash(), hash);
    let plugin = |description: &str, effect| {
        Arc::new(DynamicTool {
            spec: legion_core::proto::ToolSpec {
                name: "custom.ping".to_owned(),
                description: description.to_owned(),
                effect,
                input_schema: json!({"properties": {"x": {"maximum": 0.1, "minimum": 1e-7}}}),
            },
            reply: json!({}),
        })
    };
    let mut seen = vec![hash.clone()];
    for tool in [
        plugin("Pings.", Effect::Read),
        plugin("Pongs.", Effect::Read),
        plugin("Pongs.", Effect::Exec),
    ] {
        source.set(vec![tool]);
        let now = node.tools_hash();
        assert!(!seen.contains(&now));
        let list: Value = serde_json::from_str(&tools_text(node, Some(&seen[0]))).unwrap();
        assert_eq!(list["hash"], json!(now));
        assert_eq!(
            legion_wire::tools_hash(&legion_wire::canonical_tools(&list)),
            now
        );
        seen.push(now);
    }
    source.set(Vec::new());
    assert_eq!(node.tools_hash(), hash);
}
