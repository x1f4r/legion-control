//! The JSON every type turns into, written out in full. A test failing here means a client built
//! against the old shape would misread a node built from the new one.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use legion_proto::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Serializes `value`, compares the JSON with `expected`, and reads it back to the same value.
fn pin<T>(value: T, expected: Value)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let written = serde_json::to_value(&value).unwrap();
    assert_eq!(written, expected);
    let read: T = serde_json::from_value(expected).unwrap();
    assert_eq!(read, value);
}

#[test]
fn error_codes_are_the_closed_set_the_design_lists() {
    let written: Vec<Value> = ErrorCode::ALL
        .iter()
        .map(|code| serde_json::to_value(code).unwrap())
        .collect();
    assert_eq!(
        written,
        vec![
            json!("invalid_args"),
            json!("unknown_tool"),
            json!("not_found"),
            json!("exists"),
            json!("conflict"),
            json!("denied"),
            json!("unreachable"),
            json!("timeout"),
            json!("cancelled"),
            json!("busy"),
            json!("unsupported"),
            json!("failed"),
            json!("internal"),
        ]
    );
    for code in ErrorCode::ALL {
        assert_eq!(code.as_str().parse::<ErrorCode>().unwrap(), code);
        assert_eq!(json!(code.as_str()), serde_json::to_value(code).unwrap());
    }
    assert!(serde_json::from_value::<ErrorCode>(json!("oops")).is_err());
}

#[test]
fn an_error_body_leaves_out_what_it_does_not_have() {
    pin(
        ErrorBody::new(ErrorCode::Denied, "No."),
        json!({"code": "denied", "message": "No."}),
    );
    pin(
        ErrorBody::new(ErrorCode::Denied, "No.")
            .with_hint("Ask.")
            .with_machine("tower")
            .with_details(json!({"rule": "fs.*"})),
        json!({
            "code": "denied",
            "message": "No.",
            "hint": "Ask.",
            "machine": "tower",
            "details": {"rule": "fs.*"}
        }),
    );

    // Forward-tolerant decoding: an unknown code from a newer peer falls back to `failed` and
    // preserves the wire code under `details.unknown_code`.
    let unknown_plain: ErrorBody = serde_json::from_value(json!({
        "code": "future_code",
        "message": "Something new happened."
    }))
    .unwrap();
    assert_eq!(unknown_plain.code, ErrorCode::Failed);
    assert_eq!(unknown_plain.message, "Something new happened.");
    assert_eq!(
        unknown_plain.details,
        Some(json!({"unknown_code": "future_code"}))
    );

    let unknown_with_details: ErrorBody = serde_json::from_value(json!({
        "code": "future_code",
        "message": "Something new happened.",
        "details": {"expected": "studio", "unknown_code": "spoofed"}
    }))
    .unwrap();
    assert_eq!(unknown_with_details.code, ErrorCode::Failed);
    assert_eq!(
        unknown_with_details.details,
        Some(json!({"expected": "studio", "unknown_code": "future_code"}))
    );

    let unknown_non_object_details: ErrorBody = serde_json::from_value(json!({
        "code": "future_code",
        "message": "Something new happened.",
        "details": [1, 2]
    }))
    .unwrap();
    assert_eq!(unknown_non_object_details.code, ErrorCode::Failed);
    assert_eq!(
        unknown_non_object_details.details,
        Some(json!({"unknown_code": "future_code", "original_details": [1, 2]}))
    );
}

#[test]
fn effects_are_lower_case_words() {
    let written: Vec<Value> = Effect::ALL
        .iter()
        .map(|effect| serde_json::to_value(effect).unwrap())
        .collect();
    assert_eq!(
        written,
        vec![
            json!("read"),
            json!("write"),
            json!("exec"),
            json!("destroy"),
            json!("power"),
            json!("admin")
        ]
    );
    assert_eq!("exec".parse::<Effect>().unwrap(), Effect::Exec);
    let wrong = "raed".parse::<Effect>().unwrap_err();
    assert!(wrong.contains("read, write, exec, destroy, power, admin"));
}

#[test]
fn a_tool_of_an_effect_from_a_newer_version_does_not_spoil_the_tool_list() {
    let list: ToolList<ToolSpec> = serde_json::from_value(json!({"tools": [
        {"name": "fs.read", "description": "", "effect": "read", "input_schema": {}},
        {"name": "moon.shine", "description": "", "effect": "future", "input_schema": {}},
        {"name": "meta.init", "description": "", "effect": "admin", "input_schema": {}},
    ]}))
    .unwrap();
    let effects: Vec<Effect> = list.tools.iter().map(|tool| tool.effect).collect();
    assert_eq!(effects, [Effect::Read, Effect::Unknown, Effect::Admin]);

    // Passed on, it is spelled one way, which the next machine reads as unknown again.
    let passed_on = serde_json::to_value(&list).unwrap();
    assert_eq!(passed_on["tools"][1]["effect"], json!("unknown"));
    assert_eq!(
        serde_json::from_value::<ToolList<ToolSpec>>(passed_on).unwrap(),
        list
    );

    // An effect that is not a name at all is a broken reply, not a newer one.
    let broken = json!({"tools": [
        {"name": "fs.read", "description": "", "effect": 7, "input_schema": {}},
    ]});
    assert!(serde_json::from_value::<ToolList<ToolSpec>>(broken).is_err());
}

#[test]
fn an_unknown_effect_sorts_last_and_nobody_can_ask_for_it_by_name() {
    assert!(
        Effect::ALL.iter().all(
            |effect| *effect < Effect::Unknown && Effect::from_wire(effect.as_str()) == *effect
        )
    );
    assert_eq!(Effect::Unknown.to_string(), "unknown");
    for name in ["unknown", "future", "", "Read"] {
        assert_eq!(Effect::from_wire(name), Effect::Unknown, "{name:?}");
        assert!(name.parse::<Effect>().is_err(), "{name:?}");
        assert!(
            serde_json::from_value::<Effect>(json!(name)).is_err(),
            "{name:?}"
        );
        assert!(
            serde_json::from_value::<ToolFilter>(json!({"effect": name})).is_err(),
            "{name:?}"
        );
    }
}

#[test]
fn a_tool_spec_carries_its_schema_as_json() {
    pin(
        ToolSpec {
            name: "meta.version".into(),
            description: "Says which build runs.".into(),
            effect: Effect::Read,
            input_schema: json!({"type": "object", "additionalProperties": false}),
        },
        json!({
            "name": "meta.version",
            "description": "Says which build runs.",
            "effect": "read",
            "input_schema": {"type": "object", "additionalProperties": false}
        }),
    );
}

#[test]
fn requests_and_notifications() {
    pin(
        Request::new(1, method::CALL, json!({"tool": "meta.version"})),
        json!({"jsonrpc": "2.0", "id": 1, "method": "call", "params": {"tool": "meta.version"}}),
    );
    pin(
        Request::new("a", method::TOOLS, Value::Null),
        json!({"jsonrpc": "2.0", "id": "a", "method": "tools"}),
    );
    pin(
        Request {
            jsonrpc: Version,
            id: None,
            method: method::CANCEL.into(),
            params: json!({"id": 4}),
        },
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": 4}}),
    );
    pin(
        Notification::new(
            method::EVENT,
            json!({"id": 3, "kind": "progress", "data": {"done": 1}}),
        ),
        json!({"jsonrpc": "2.0", "method": "event", "params": {"id": 3, "kind": "progress", "data": {"done": 1}}}),
    );
}

#[test]
fn a_request_speaking_another_jsonrpc_or_a_fractional_id_is_refused() {
    let other = json!({"jsonrpc": "1.0", "id": 1, "method": "call"});
    assert!(serde_json::from_value::<Request>(other).is_err());
    let fractional = json!({"jsonrpc": "2.0", "id": 1.5, "method": "call"});
    assert!(serde_json::from_value::<Request>(fractional).is_err());
}

#[test]
fn responses_have_a_result_or_an_error() {
    pin(
        Response::ok(Some(Id::Number(7)), json!({"version": "0.1.0"})),
        json!({"jsonrpc": "2.0", "id": 7, "result": {"version": "0.1.0"}}),
    );
    pin(
        Response::error(
            Some(Id::String("x".into())),
            RpcError::new(
                TOOL_ERROR,
                ErrorBody::new(ErrorCode::NotFound, "No such file."),
            ),
        ),
        json!({
            "jsonrpc": "2.0",
            "id": "x",
            "error": {
                "code": -32000,
                "message": "No such file.",
                "data": {"code": "not_found", "message": "No such file."}
            }
        }),
    );
    pin(
        Response::error(
            None,
            RpcError::new(
                PARSE_ERROR,
                ErrorBody::new(ErrorCode::InvalidArgs, "Not JSON."),
            ),
        ),
        json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32700,
                "message": "Not JSON.",
                "data": {"code": "invalid_args", "message": "Not JSON."}
            }
        }),
    );
}

#[test]
fn hello() {
    pin(
        HelloParams {
            client: "legion".into(),
            version: "0.1.0".into(),
            protocol: PROTOCOL,
        },
        json!({"client": "legion", "version": "0.1.0", "protocol": 1}),
    );
    pin(
        HelloResult {
            node: "tower".into(),
            node_explicit: None,
            node_id: None,
            version: "0.1.0".into(),
            build: None,
            protocol: 1,
            os: "linux".into(),
            arch: "x86_64".into(),
            systems: vec![],
            system: None,
            boot_id: None,
        },
        json!({
            "node": "tower",
            "version": "0.1.0",
            "protocol": 1,
            "os": "linux",
            "arch": "x86_64",
            "systems": []
        }),
    );
    pin(
        HelloResult {
            node: "tower".into(),
            node_explicit: Some(true),
            node_id: Some("0123456789abcdef0123456789abcdef".into()),
            version: "0.1.0".into(),
            build: Some("a59ec0d12345".into()),
            protocol: 1,
            os: "linux".into(),
            arch: "x86_64".into(),
            systems: vec!["linux".into(), "windows".into()],
            system: Some("linux".into()),
            boot_id: Some("0f5b7c1e-2d1a-4c8e-9b3f-5a6d7e8f9012".into()),
        },
        json!({
            "node": "tower",
            "node_explicit": true,
            "node_id": "0123456789abcdef0123456789abcdef",
            "version": "0.1.0",
            "build": "a59ec0d12345",
            "protocol": 1,
            "os": "linux",
            "arch": "x86_64",
            "systems": ["linux", "windows"],
            "system": "linux",
            "boot_id": "0f5b7c1e-2d1a-4c8e-9b3f-5a6d7e8f9012"
        }),
    );
    pin(
        HelloResult {
            node: "someones-laptop".into(),
            node_explicit: Some(false),
            node_id: None,
            version: "0.1.0".into(),
            build: None,
            protocol: 1,
            os: "macos".into(),
            arch: "aarch64".into(),
            systems: vec![],
            system: None,
            boot_id: None,
        },
        json!({
            "node": "someones-laptop",
            "node_explicit": false,
            "version": "0.1.0",
            "protocol": 1,
            "os": "macos",
            "arch": "aarch64",
            "systems": []
        }),
    );
}

#[test]
fn tools() {
    pin(ToolsParams { if_hash: None }, json!({}));
    pin(
        ToolsResult {
            tools: vec![],
            hash: None,
            same: false,
        },
        json!({"tools": []}),
    );
}

#[test]
fn tools_by_hash() {
    let hash = "0011223344556677".to_owned();
    pin(
        ToolsParams {
            if_hash: Some(hash.clone()),
        },
        json!({"if_hash": hash}),
    );
    pin(
        ToolsResult {
            tools: vec![],
            hash: Some(hash.clone()),
            same: true,
        },
        json!({"tools": [], "hash": hash, "same": true}),
    );
}

/// What a node writes that uses none of the newer fields, byte for byte as an older one wrote it.
#[test]
fn requests_without_the_newer_fields_are_written_as_before() {
    assert_eq!(
        serde_json::to_string(&ToolsParams::default()).unwrap(),
        "{}"
    );
    let list = ToolList::from(vec!["fs.read", "sys.info"]);
    assert_eq!(
        serde_json::to_string(&list).unwrap(),
        r#"{"tools":["fs.read","sys.info"]}"#
    );
    let call = CallParams {
        tool: "fs.read".into(),
        args: json!({"path": "~/notes.txt"}),
        as_principal: Some("owner".into()),
        on: None,
        hops: 1,
    };
    let written = r#"{"tool":"fs.read","args":{"path":"~/notes.txt"},"as":"owner","hops":1}"#;
    assert_eq!(serde_json::to_string(&call).unwrap(), written);
    let params = with_behalf(serde_json::to_value(&call).unwrap(), &[]);
    assert_eq!(serde_json::to_string(&params).unwrap(), written);
}

#[test]
fn a_call_says_for_whom_it_is_made() {
    let call = json!({"tool": "meta.version", "args": {}});
    let ids: Vec<String> = (0..10).map(|n| format!("{n:064x}")).collect();
    let params = with_behalf(call.clone(), &ids[..2]);
    assert_eq!(
        params,
        json!({"tool": "meta.version", "args": {}, "behalf": [ids[0], ids[1]]})
    );
    assert_eq!(behalf_of(&params), ids[..2]);
    // An older node, which reads the call without this field, still reads the call.
    let read: CallParams = serde_json::from_value(params).unwrap();
    assert_eq!(read.tool, "meta.version");

    // Never more than eight, whoever wrote them.
    assert_eq!(
        behalf_of(&with_behalf(call.clone(), &ids)),
        ids[..MAX_BEHALF]
    );
    let mut long = call.clone();
    long["behalf"] = json!(ids);
    assert_eq!(behalf_of(&long), ids[..MAX_BEHALF]);

    for none in [json!(null), json!("a"), json!({"a": 1}), json!([1, null])] {
        let mut odd = call.clone();
        odd["behalf"] = none;
        assert!(behalf_of(&odd).is_empty());
    }
    assert!(behalf_of(&call).is_empty());
}

#[test]
fn call_spells_as_and_on_the_way_the_design_does() {
    pin(
        CallParams {
            tool: "fs.read".into(),
            args: json!({"path": "~/notes.txt"}),
            as_principal: Some("agent:claude".into()),
            on: Some(Target::One("tower".into())),
            hops: 0,
        },
        json!({"tool": "fs.read", "args": {"path": "~/notes.txt"}, "as": "agent:claude", "on": "tower"}),
    );
    pin(
        CallParams {
            tool: "meta.version".into(),
            args: json!({}),
            as_principal: None,
            on: Some(Target::One("pi".into())),
            hops: 2,
        },
        json!({"tool": "meta.version", "args": {}, "on": "pi", "hops": 2}),
    );
    let bare: CallParams = serde_json::from_value(json!({"tool": "meta.version"})).unwrap();
    assert_eq!(bare.args, json!({}));
    assert_eq!(bare.as_principal, None);
    assert_eq!(bare.on, None);
    assert_eq!(bare.hops, 0);
}

#[test]
fn params_accept_fields_a_newer_client_adds() {
    let call: CallParams =
        serde_json::from_value(json!({"tool": "meta.version", "deadline": 5})).unwrap();
    assert_eq!(call.tool, "meta.version");
}

#[test]
fn cancel_and_event() {
    pin(CancelParams { id: Id::Number(3) }, json!({"id": 3}));
    pin(CancelResult {}, json!({}));
    pin(
        EventParams {
            id: Id::String("c1".into()),
            kind: EventKind::Stdout,
            data: json!("hello\n"),
            machine: None,
        },
        json!({"id": "c1", "kind": "stdout", "data": "hello\n"}),
    );
    pin(
        EventParams {
            id: Id::Number(2),
            kind: EventKind::Progress,
            data: json!({"step": 1}),
            machine: Some("tower".into()),
        },
        json!({"id": 2, "kind": "progress", "data": {"step": 1}, "machine": "tower"}),
    );
    for (kind, word) in [
        (EventKind::Stdout, "stdout"),
        (EventKind::Stderr, "stderr"),
        (EventKind::Progress, "progress"),
        (EventKind::Log, "log"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(word));
        assert_eq!(kind.as_str(), word);
    }
}

#[test]
fn a_target_is_a_name_a_list_or_all() {
    pin(Target::One("tower".into()), json!("tower"));
    pin(Target::All, json!("all"));
    pin(
        Target::Many(vec!["tower".into(), "pi".into()]),
        json!(["tower", "pi"]),
    );
    for wrong in [
        json!(""),
        json!([]),
        json!(["tower", ""]),
        json!(["all", "pi"]),
        json!(3),
        json!("two words"),
    ] {
        assert!(
            serde_json::from_value::<Target>(wrong.clone()).is_err(),
            "{wrong} was accepted"
        );
    }
}

#[test]
fn the_command_line_writes_a_target_with_commas() {
    assert_eq!(Target::parse("all").unwrap(), Target::All);
    assert_eq!(Target::parse("tower").unwrap(), Target::One("tower".into()));
    assert_eq!(
        Target::parse("tower, pi").unwrap(),
        Target::Many(vec!["tower".into(), "pi".into()])
    );
    assert!(Target::parse("").is_err());
    assert!(Target::parse("tower,").is_err());
    assert!(Target::parse("tower,all").is_err());
    assert_eq!(Target::One("pi".into()).single(), Some("pi"));
    assert_eq!(Target::Many(vec!["pi".into()]).single(), Some("pi"));
    assert_eq!(
        Target::Many(vec!["pi".into(), "tower".into()]).single(),
        None
    );
    assert_eq!(Target::All.single(), None);
}

#[test]
fn fan_out_gives_each_machine_ok_or_error() {
    let mut results = BTreeMap::new();
    results.insert("pi".into(), MachineOutcome::Ok(json!({"up": true})));
    results.insert(
        "tower".into(),
        MachineOutcome::Error(ErrorBody::new(ErrorCode::Unreachable, "Asleep.")),
    );
    pin(
        FanOut { results },
        json!({"results": {
            "pi": {"ok": {"up": true}},
            "tower": {"error": {"code": "unreachable", "message": "Asleep."}}
        }}),
    );
}

/// A local tag says which part of this process made an error. It never reaches the wire and is
/// never read from it, so a peer cannot make an error look like one this process made.
#[test]
fn a_local_tag_never_crosses_the_wire() {
    let tagged = ErrorBody::new(ErrorCode::Unsupported, "Kept a request back.")
        .with_machine("pi")
        .with_details(json!({"reason": "seal_required"}))
        .with_local_tag("relay_gate");
    assert_eq!(tagged.local_tag(), Some("relay_gate"));

    let written = serde_json::to_value(&tagged).unwrap();
    assert_eq!(
        written,
        json!({
            "code": "unsupported",
            "message": "Kept a request back.",
            "machine": "pi",
            "details": {"reason": "seal_required"}
        })
    );

    let read: ErrorBody = serde_json::from_value(json!({
        "code": "unsupported",
        "message": "Kept a request back.",
        "machine": "pi",
        "details": {"reason": "seal_required"},
        "local_tag": "relay_gate"
    }))
    .unwrap();
    assert_eq!(read.local_tag(), None);
    assert_ne!(read, tagged);
}
