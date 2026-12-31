#![allow(clippy::unwrap_used, reason = "unit tests")]

use plak_client::Error;
use plakd_wire_types::projects::{Project, Repository};
use plakd_wire_types::topology::{NodeStatus, TreeAdmissionState, WorkspaceMode};
use plakd_wire_types::v14::{LiveWork, SessionRow};
use plakd_wire_types::views::{NodeDormancy, NodeView, ProcessStatus, ProcessView, TreeView};
use plakd_wire_types::wire::RunnerLabel;
use plakd_wire_types::workspace_view::{
    ChangesContent, ChangesEntry, ChangesObservation, ChangesRepository, ChangesStatusResponse,
};
use serde_json::{Map, Value, json};

use super::inspect::{
    DiffData, Include, added_diff, agent_value, assemble, decode_untracked_utf8, parse_diff_path,
    parse_include, process_value, workspace_error,
};
use super::{
    Arguments, INSTRUCTIONS, MAX_BYTES, MAX_JSONRPC_ID_BYTES, MAX_SESSIONS, ParsedEnvelope,
    Reported, TOOLS, bound_multi_wait, build_list, check_title, cut, cut_json_string, first_row,
    is_active_row, is_running_row, match_project, parse_envelope, resolve_from_rows, tool_hint,
    tools,
};

fn args(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn session_row(
    id: &str,
    machine: &str,
    activity: &str,
    children: u32,
    processes: u32,
    held_children: u32,
) -> SessionRow {
    serde_json::from_value(json!({
        "session": id,
        "node": {"tree_id": id, "agent_id": id},
        "title": format!("task {id}"),
        "workspace": "/work",
        "runner": {"name": machine, "runner_id": format!("rid-{machine}")},
        "runner_status": {"status": "ready"},
        "attention": [],
        "cost_root": {"status": "unknown"},
        "cost_tree": {"cost": {"status": "unknown"}, "complete": false},
        "activity_seq": 1,
        "archived": false,
        "superseded_by": null,
        "differences": [],
        "created_at": 1,
        "updated_at": 2,
        "residency": "resident",
        "activity": activity,
        "live_work": LiveWork { children, processes, held_children },
        "environment": "host"
    }))
    .unwrap()
}

fn project(id: &str, name: &str) -> Project {
    Project {
        id: id.to_owned(),
        revision: 1,
        name: name.to_owned(),
        repository: Repository::parse(&format!("https://github.com/org/{id}.git")).unwrap(),
        folders: Vec::new(),
        profile: None,
        needs: Vec::new(),
        created_at: 1,
        updated_at: 1,
    }
}

fn node_view(
    agent_id: &str,
    parent: Option<&str>,
    status: NodeStatus,
    active_turn: bool,
    template: Option<&str>,
) -> NodeView {
    NodeView {
        runner: RunnerLabel {
            name: "box".into(),
            runner_id: "r1".into(),
        },
        agent_id: agent_id.into(),
        parent_agent_id: parent.map(str::to_owned),
        depth: u8::from(parent.is_some()),
        status,
        attempt_status: None,
        attempt_seq: None,
        attempt_id: None,
        attempts: Vec::new(),
        tier: None,
        description: format!("work on {agent_id}"),
        prompt: String::new(),
        workspace_path: "/work".into(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_status: None,
        candidate_id: None,
        result: None,
        blocked: None,
        usage: None,
        active_turn,
        live_progress: None,
        unread_mail: 0,
        has_session: true,
        template: template.map(str::to_owned),
        model_account: "claude".into(),
        model_tuple: "claude-sonnet-4".into(),
        model_effort: None,
        turns: Some(1),
        started_at_unix: None,
        ended_at_unix: None,
        fault: None,
        recovery_abandoned: false,
        waiting_on: None,
        dormancy: NodeDormancy::default(),
        interrupt_cause: None,
        continuation: None,
    }
}

#[test]
fn tools_list_exposes_eight_strict_concise_tools() {
    let listed = tools();
    let items = listed["tools"].as_array().unwrap();
    let names: Vec<&str> = items
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, TOOLS);
    assert_eq!(names.len(), 8);
    assert!(INSTRUCTIONS.contains("plak_inspect"));
    assert!(INSTRUCTIONS.contains("plak_wait"));
    for item in items {
        let description = item["description"].as_str().unwrap();
        assert!(
            description.len() < 400,
            "{} description too long: {}",
            item["name"],
            description.len()
        );
        let schema = &item["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = schema["properties"].as_object().unwrap();
        for req in schema["required"].as_array().unwrap() {
            let key = req.as_str().unwrap();
            assert!(
                props.contains_key(key),
                "{} missing required prop {key}",
                item["name"]
            );
        }
    }
    let stop = items.iter().find(|t| t["name"] == "plak_stop").unwrap();
    assert_eq!(
        stop["inputSchema"]["properties"]["mode"]["enum"],
        json!(["interrupt", "stop", "archive"])
    );
    let wait = items.iter().find(|t| t["name"] == "plak_wait").unwrap();
    assert_eq!(
        wait["inputSchema"]["properties"]["wait_for"]["enum"],
        json!(["any", "all"])
    );
}

#[test]
fn only_an_oversized_row_needs_a_partial_row_marker() {
    let exact = "é".repeat(10_000);
    assert_eq!(first_row(&exact), None);
    assert_eq!(
        first_row(&format!("{exact}x")),
        Some(format!("{}…", "é".repeat(9_998)))
    );
}

#[test]
fn a_cut_keeps_whole_characters() {
    assert_eq!(cut("abc", 3), ("abc", false));
    assert_eq!(cut("aé", 2), ("a", true));
    assert_eq!(cut("aéb", 3), ("aé", true));
}

#[test]
fn cut_json_string_bounds_escaped_bytes_on_char_boundaries() {
    assert_eq!(cut_json_string("abc", 5), ("abc", false));
    let (head, was_cut) = cut_json_string("a\nb\nc", 6);
    assert!(was_cut);
    assert!(serde_json::to_string(head).unwrap().len() <= 6);
    assert_eq!(head, "a\nb");

    // Multibyte prefix boundary regressions (binary search must never skip a valid prefix).
    assert_eq!(cut_json_string("éx", 4), ("é", true));
    assert_eq!(cut_json_string("🦀x", 6), ("🦀", true));
    assert_eq!(cut_json_string("é", 4), ("é", false));
    assert_eq!(cut_json_string("é", 3), ("", true));

    // Exhaustive oracle check across ASCII, 2/3/4-byte UTF-8 and JSON-escaped characters.
    let samples = ["éx", "🦀x", "aéb\"c\\d\ne", "中🦀\"\\\n\u{0001}z"];
    for sample in samples {
        for limit in 0..=28 {
            let expected = if limit < 2 {
                ""
            } else {
                sample
                    .char_indices()
                    .map(|(i, ch)| &sample[..i + ch.len_utf8()])
                    .take_while(|prefix| serde_json::to_string(prefix).unwrap().len() <= limit)
                    .last()
                    .unwrap_or("")
            };
            let (got, was_cut) = cut_json_string(sample, limit);
            assert_eq!(got, expected, "sample={sample:?} limit={limit}");
            assert_eq!(was_cut, got.len() < sample.len());
        }
    }

    let tricky = "é\"\n\\".repeat(500);
    for limit in [0, 1, 2, 3, 7, 13, 64, 512] {
        let (head, was_cut) = cut_json_string(&tricky, limit);
        assert!(was_cut);
        let encoded = serde_json::to_string(head).unwrap();
        if limit >= 2 {
            assert!(
                encoded.len() <= limit,
                "limit={limit} got {}",
                encoded.len()
            );
        } else {
            assert_eq!(head, "");
        }
    }
}

#[test]
fn parse_envelope_validates_jsonrpc_id_method_and_params() {
    assert!(matches!(
        parse_envelope(b"{not json"),
        ParsedEnvelope::Error {
            id: Value::Null,
            code: -32700,
            ..
        }
    ));
    assert!(matches!(
        parse_envelope(b"[]"),
        ParsedEnvelope::Error {
            id: Value::Null,
            code: -32600,
            ..
        }
    ));
    // Missing/wrong jsonrpc.
    assert!(matches!(
        parse_envelope(br#"{"id":1,"method":"ping"}"#),
        ParsedEnvelope::Error { code: -32600, .. }
    ));
    assert!(matches!(
        parse_envelope(br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#),
        ParsedEnvelope::Error { code: -32600, .. }
    ));
    // Invalid ids: null, bool, float, oversized string.
    let too_long = format!(
        r#"{{"jsonrpc":"2.0","id":"{}","method":"ping"}}"#,
        "a".repeat(MAX_JSONRPC_ID_BYTES + 1)
    );
    for bad in [
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        &too_long,
    ] {
        assert!(
            matches!(
                parse_envelope(bad.as_bytes()),
                ParsedEnvelope::Error {
                    id: Value::Null,
                    code: -32600,
                    ..
                }
            ),
            "expected -32600 for {bad}"
        );
    }
    // Non-string method.
    assert!(matches!(
        parse_envelope(br#"{"jsonrpc":"2.0","id":1,"method":42}"#),
        ParsedEnvelope::Error { code: -32600, .. }
    ));
    // Non-object params.
    for bad_params in ["null", "[]", "\"x\"", "1"] {
        let line = format!(r#"{{"jsonrpc":"2.0","id":7,"method":"ping","params":{bad_params}}}"#);
        assert!(
            matches!(
                parse_envelope(line.as_bytes()),
                ParsedEnvelope::Error {
                    id: Value::Number(_),
                    code: -32602,
                    ..
                }
            ),
            "expected -32602 for {line}"
        );
    }
    // Valid notification produces no reply.
    assert_eq!(
        parse_envelope(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        ParsedEnvelope::Notification
    );
    // Valid max-length string id and negative integer id.
    let max_id = format!(
        r#"{{"jsonrpc":"2.0","id":"{}","method":"ping"}}"#,
        "a".repeat(MAX_JSONRPC_ID_BYTES)
    );
    assert!(matches!(
        parse_envelope(max_id.as_bytes()),
        ParsedEnvelope::Request { .. }
    ));
    assert!(matches!(
        parse_envelope(br#"{"jsonrpc":"2.0","id":-1,"method":"ping"}"#),
        ParsedEnvelope::Request { .. }
    ));
}

#[test]
fn seconds_argument_enforces_strict_integer_bounds() {
    let parse = |val: Option<Value>| {
        let mut map = Map::new();
        if let Some(v) = val {
            map.insert("timeout_seconds".into(), v);
        }
        Arguments(&map).seconds("timeout_seconds")
    };
    assert_eq!(parse(None).unwrap().as_secs(), 50);
    assert_eq!(parse(Some(json!(0))).unwrap().as_secs(), 0);
    assert_eq!(parse(Some(json!(50))).unwrap().as_secs(), 50);
    for bad in [
        json!(null),
        json!(51),
        json!(9999),
        json!(-1),
        json!(1.5),
        json!("5"),
        json!(true),
    ] {
        let err = parse(Some(bad.clone())).unwrap_err();
        assert!(
            err.message.contains("integer from 0 to 50"),
            "{bad}: {}",
            err.message
        );
    }
}

#[test]
fn resolve_from_rows_handles_exact_prefix_last_ambiguous_and_missing() {
    let mut archived = session_row(
        "cccc3333-0000-4000-8000-000000000003",
        "box",
        "idle",
        0,
        0,
        0,
    );
    archived.archived = true;
    archived.updated_at = 999;
    let mut older = session_row(
        "aaaa1111-0000-4000-8000-000000000001",
        "box",
        "idle",
        0,
        0,
        0,
    );
    older.updated_at = 10;
    let mut newer = session_row(
        "aaaa2222-0000-4000-8000-000000000002",
        "box",
        "busy",
        0,
        0,
        0,
    );
    newer.updated_at = 20;
    let rows = vec![older.clone(), newer.clone(), archived];

    assert_eq!(
        resolve_from_rows(&rows, &older.session).unwrap().session,
        older.session
    );
    assert_eq!(
        resolve_from_rows(&rows, "aaaa22").unwrap().session,
        newer.session
    );
    assert_eq!(
        resolve_from_rows(&rows, "@last").unwrap().session,
        newer.session
    );
    assert!(resolve_from_rows(&rows, "aaaa").is_err());
    assert!(resolve_from_rows(&rows, "zzzz").is_err());
}

#[test]
fn command_hints_become_tools() {
    assert_eq!(tool_hint("plak wait 9f2c"), "plak_wait");
    assert_eq!(tool_hint("plak log 9f2c"), "plak_read");
    assert_eq!(tool_hint("plak agents 9f2c"), "plak_inspect");
    assert_eq!(
        tool_hint("plak send 9f2c --queue PROMPT, or plak send 9f2c --steer PROMPT"),
        "plak_send with mode queue or steer, or plak_wait"
    );
    assert_eq!(tool_hint("plak status"), "plak status");
    assert_eq!(
        tool_hint("plak run --account KIND=ACCOUNT; see plak accounts"),
        "give accounts as KIND=ACCOUNT (see plak_catalog)"
    );
    assert!(tool_hint("--workspace PATH").contains("project"));
}

/// Both shapes give the same choices `plak run --account` takes.
#[test]
fn accounts_take_a_list_or_an_object() {
    let read = |value: Value| {
        let mut map = Map::new();
        map.insert("accounts".to_owned(), value);
        Arguments(&map).accounts("accounts")
    };
    assert_eq!(
        read(json!(["claude=work", "openai=personal"])).ok(),
        Some(vec!["claude=work".to_owned(), "openai=personal".to_owned()])
    );
    assert_eq!(
        read(json!({"claude": "work"})).ok(),
        Some(vec!["claude=work".to_owned()])
    );
    assert_eq!(read(json!(null)).ok(), Some(Vec::new()));
    assert!(read(json!("claude=work")).is_err());
    assert!(read(json!([1])).is_err());
    assert!(read(json!({"claude": 1})).is_err());
}

#[test]
fn title_validation_matches_wire_bounds() {
    assert_eq!(check_title(None).unwrap(), None);
    assert_eq!(
        check_title(Some("Fix auth race".into())).unwrap(),
        Some("Fix auth race".into())
    );
    assert!(check_title(Some("🦀".repeat(128))).is_ok());
    assert!(check_title(Some(String::new())).is_err());
    assert!(check_title(Some("   ".into())).is_err());
    assert!(check_title(Some("a".repeat(129))).is_err());
    assert!(check_title(Some("line1\nline2".into())).is_err());
}

#[test]
fn project_matching_supports_id_name_and_prefix_and_refuses_ambiguity() {
    let projects = vec![
        project("aaaa1111-0000-4000-8000-000000000001", "Plak"),
        project("aaaa2222-0000-4000-8000-000000000002", "Alpha"),
        project("bbbb3333-0000-4000-8000-000000000003", "alpha"),
    ];
    assert_eq!(
        match_project(&projects, "aaaa1111-0000-4000-8000-000000000001")
            .unwrap()
            .name,
        "Plak"
    );
    assert_eq!(match_project(&projects, "Plak").unwrap().id, projects[0].id);
    assert_eq!(match_project(&projects, "plak").unwrap().id, projects[0].id);
    assert_eq!(
        match_project(&projects, "Alpha").unwrap().id,
        projects[1].id
    );
    assert_eq!(
        match_project(&projects, "bbbb33").unwrap().id,
        projects[2].id
    );
    // Ambiguous case-insensitive name.
    assert!(match_project(&projects, "ALPHA").is_err());
    // Ambiguous prefix.
    assert!(match_project(&projects, "aaaa").is_err());
    // Missing.
    let err = match_project(&projects, "missing").unwrap_err();
    assert_eq!(err.hint.as_deref(), Some("plak_catalog"));
}

#[test]
fn sessions_argument_enforces_bounds_and_uniqueness() {
    let parse = |val: Value| {
        let map = args(&json!({"sessions": val}));
        Arguments(&map).sessions("sessions")
    };
    assert_eq!(parse(json!(null)).unwrap(), None);
    assert_eq!(
        parse(json!(["s1", "s2"])).unwrap(),
        Some(vec!["s1".into(), "s2".into()])
    );
    assert!(parse(json!([])).is_err());
    assert!(parse(json!("s1")).is_err());
    assert!(parse(json!(["s1", "s1"])).is_err());
    assert!(parse(json!(["s1", "  "])).is_err());
    let eleven: Vec<String> = (0..11).map(|i| format!("s{i}")).collect();
    assert!(parse(json!(eleven)).is_err());
}

#[test]
fn list_filters_by_machine_and_active_and_surfaces_live_work() {
    let rows = vec![
        session_row("s-busy", "box-a", "busy", 2, 1, 0),
        session_row("s-idle", "box-a", "idle", 0, 0, 0),
        session_row("s-stopped", "box-a", "stopped", 0, 0, 0),
        session_row("s-proc", "box-b", "idle", 0, 3, 0),
        session_row("s-held", "box-b", "held_after_loss", 0, 0, 1),
    ];
    assert!(is_active_row(&rows[0]));
    assert!(!is_active_row(&rows[1]));
    assert!(!is_active_row(&rows[2]));
    assert!(is_active_row(&rows[3]));
    assert!(is_active_row(&rows[4]));

    assert!(is_running_row(&rows[0]));
    assert!(!is_running_row(&rows[1]));
    assert!(!is_running_row(&rows[2]));
    assert!(is_running_row(&rows[3]));
    assert!(!is_running_row(&rows[4]));

    let all = build_list(&rows, None, false);
    let listed = all["sessions"].as_array().unwrap();
    assert_eq!(listed.len(), 5);
    assert_eq!(listed[0]["children"], 2);
    assert_eq!(listed[0]["processes"], 1);
    assert!(listed[1].get("children").is_none());
    assert!(listed[1].get("processes").is_none());
    assert_eq!(listed[4]["held_children"], 1);

    let active = build_list(&rows, None, true);
    let ids: Vec<&str> = active["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["s-busy", "s-proc", "s-held"]);

    let box_b = build_list(&rows, Some("box-b"), false);
    assert_eq!(box_b["sessions"].as_array().unwrap().len(), 2);

    let by_rid = build_list(&rows, Some("rid-box-a"), true);
    assert_eq!(by_rid["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(by_rid["sessions"][0]["session"], "s-busy");

    // `more` reflects filtered count above MAX_SESSIONS.
    let many: Vec<SessionRow> = (0..(MAX_SESSIONS + 5))
        .map(|i| session_row(&format!("m{i}"), "box-a", "busy", 0, 0, 0))
        .collect();
    let capped = build_list(&many, Some("box-a"), true);
    assert_eq!(capped["sessions"].as_array().unwrap().len(), MAX_SESSIONS);
    assert_eq!(capped["more"], 5);
}

#[test]
fn multi_wait_bounding_preserves_true_totals_and_caps_extreme_notes() {
    let mut settled = Vec::new();
    settled.push(Reported {
        value: json!({
            "session": "00000000-0000-4000-8000-000000000001",
            "state": "idle",
            "outcome": "completed",
            "text": "short answer"
        }),
        full_text_bytes: Some("short answer".len()),
    });
    // Pre-truncated 30,000-byte answer (already capped to 20,000 in `report`).
    let pre_capped = "x".repeat(MAX_BYTES);
    settled.push(Reported {
        value: json!({
            "session": "00000000-0000-4000-8000-000000000002",
            "state": "idle",
            "outcome": "completed",
            "text": pre_capped,
            "text_cut": "the first 20000 of 30000 bytes; plak log 00000000-0000-4000-8000-000000000002 prints it whole"
        }),
        full_text_bytes: Some(30_000),
    });
    for i in 3..=10 {
        let body = "line \"quoted\" é\n".repeat(400);
        let total = body.len();
        settled.push(Reported {
            value: json!({
                "session": format!("00000000-0000-4000-8000-0000000000{i:02}"),
                "state": "idle",
                "outcome": "completed",
                "text": body
            }),
            full_text_bytes: Some(total),
        });
    }
    let bounded = bound_multi_wait(
        settled,
        &["00000000-0000-4000-8000-000000000099".into()],
        Vec::new(),
        Map::new(),
        true,
    );
    let encoded = bounded.to_string();
    assert!(
        encoded.len() <= MAX_BYTES,
        "multi-wait exceeded MAX_BYTES: {}",
        encoded.len()
    );
    assert_eq!(bounded["settled"][0]["text"], "short answer");
    assert!(bounded["settled"][0].get("text_cut").is_none());
    let cut_note = bounded["settled"][1]["text_cut"].as_str().unwrap();
    assert!(
        cut_note.contains("of 30000 bytes"),
        "expected true pre-truncation total in {cut_note}"
    );
    assert_eq!(bounded["timed_out"], true);
    assert!(bounded.get("waiting").is_none());
    assert!(bounded.get("errors").is_none());

    // Extreme stress: huge `errors`, `waiting`, `answer_error`, and `text` still fit in MAX_BYTES
    // while keeping every session ID and state intact.
    let huge_settled: Vec<Reported> = (1..=4)
        .map(|i| {
            let text = "a".repeat(6_000);
            Reported {
                value: json!({
                    "session": format!("00000000-0000-4000-8000-00000000000{i}"),
                    "state": "idle",
                    "outcome": "completed",
                    "text": text,
                    "answer_error": "e".repeat(4_000),
                }),
                full_text_bytes: Some(6_000),
            }
        })
        .collect();
    let huge_errors: Vec<Value> = (5..=7)
        .map(|i| {
            json!({
                "session": format!("00000000-0000-4000-8000-00000000000{i}"),
                "error": "x".repeat(5_000),
            })
        })
        .collect();
    let mut huge_waiting = Map::new();
    for i in 8..=10 {
        huge_waiting.insert(
            format!("00000000-0000-4000-8000-0000000000{i:02}"),
            "w".repeat(5_000).into(),
        );
    }
    let running: Vec<String> = (8..=10)
        .map(|i| format!("00000000-0000-4000-8000-0000000000{i:02}"))
        .collect();
    let extreme = bound_multi_wait(huge_settled, &running, huge_errors, huge_waiting, true);
    assert!(
        extreme.to_string().len() <= MAX_BYTES,
        "extreme multi-wait exceeded MAX_BYTES: {}",
        extreme.to_string().len()
    );
    assert_eq!(extreme["settled"].as_array().unwrap().len(), 4);
    assert_eq!(extreme["errors"].as_array().unwrap().len(), 3);
    assert_eq!(extreme["running"].as_array().unwrap().len(), 3);
    assert_eq!(extreme["waiting"].as_object().unwrap().len(), 3);
}

#[test]
fn inspect_argument_parsing_validates_include_and_diff_path() {
    assert_eq!(
        parse_include(&Arguments(&args(&json!({}))), false).unwrap(),
        Include::ALL
    );
    assert_eq!(
        parse_include(&Arguments(&args(&json!({"include": ["agents"]}))), false).unwrap(),
        Include {
            agents: true,
            processes: false,
            changes: false,
        }
    );
    assert!(parse_include(&Arguments(&args(&json!({"include": []}))), false).is_err());
    assert!(parse_include(&Arguments(&args(&json!({"include": []}))), true).is_ok());
    assert!(parse_include(&Arguments(&args(&json!({"include": ["bogus"]}))), false).is_err());

    assert_eq!(parse_diff_path(None).unwrap(), None);
    assert_eq!(
        parse_diff_path(Some("./src//lib.rs".into())).unwrap(),
        Some("src/lib.rs".into())
    );
    assert!(parse_diff_path(Some("a".repeat(4096))).is_ok());
    let too_long = "a".repeat(4097);
    for bad in [
        "",
        "  ",
        "/etc/passwd",
        "../secret",
        "a/../../b",
        ".git/config",
        "sub/.jj/store",
        ".",
        "a\0b",
        "a\nb",
        "a\rb",
        "a\tb",
        too_long.as_str(),
    ] {
        assert!(parse_diff_path(Some(bad.into())).is_err(), "{bad}");
    }
}

#[test]
fn inspect_helpers_format_agents_processes_untracked_diffs_and_errors() {
    let root = node_view("t1", None, NodeStatus::Running, true, None);
    let root_val = agent_value(&root);
    assert_eq!(root_val["agent"], "t1");
    assert_eq!(root_val["state"], "busy");
    assert!(root_val.get("parent").is_none());
    assert!(root_val.get("template").is_none());
    assert_eq!(root_val["model"], "claude=claude-sonnet-4");

    let child = node_view(
        "c1",
        Some("t1"),
        NodeStatus::Completed,
        false,
        Some("coder"),
    );
    let child_val = agent_value(&child);
    assert_eq!(child_val["agent"], "c1");
    assert_eq!(child_val["state"], "completed");
    assert_eq!(child_val["parent"], "t1");
    assert_eq!(child_val["template"], "coder");

    let proc_view = ProcessView {
        id: "p1".into(),
        command: "cargo test\n--all".into(),
        owner: "c1".into(),
        started_at: 10,
        elapsed_ms: 250,
        status: ProcessStatus::Exited(Some(0)),
        output: "ok".into(),
    };
    let pv = process_value(&proc_view);
    assert_eq!(pv["id"], "p1");
    assert_eq!(pv["state"], "exited");
    assert_eq!(pv["exit"], 0);
    assert_eq!(pv["owner"], "c1");
    assert_eq!(pv["command"], "cargo test…");

    let patch = added_diff("new.txt", "hello\nworld");
    assert!(patch.contains("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+hello\n+world"));
    assert!(patch.contains("No newline at end of file"));

    let escaped = added_diff("evil\npath.txt", "ok\n");
    assert!(escaped.starts_with("--- /dev/null\n+++ \"evil\\npath.txt\"\n"));

    // Non-final UTF-8 page boundary allows trailing split multi-byte char; invalid bytes or
    // trailing incomplete bytes on the final page remain binary.
    assert_eq!(decode_untracked_utf8(b"caf\xc3", true), Some("caf"));
    assert_eq!(decode_untracked_utf8(b"caf\xc3", false), None);
    assert_eq!(decode_untracked_utf8(b"caf\xc3\xa9", false), Some("café"));
    assert_eq!(decode_untracked_utf8(b"caf\xff\xc3", true), None);
    assert_eq!(decode_untracked_utf8(b"a\0b\xc3", true), None);

    let http_err = Error::Http {
        status: 422,
        path: "/api/sessions/s/changes/status".into(),
        body: r#"{"error":"not_a_repository"}"#.into(),
    };
    assert_eq!(workspace_error(&http_err), "not_a_repository");
}

#[test]
fn inspect_assembly_stays_within_max_bytes_and_handles_partial_errors() {
    let tree = TreeView {
        tree_id: "t1".into(),
        revision: 1,
        state: TreeAdmissionState::Live,
        solicited: true,
        nodes: (0..100)
            .map(|i| {
                node_view(
                    &format!("c{i}"),
                    (i > 0).then_some("c0"),
                    NodeStatus::Running,
                    true,
                    Some("coder"),
                )
            })
            .collect(),
    };
    let status = ChangesStatusResponse {
        repository: ChangesRepository {
            workspace: "/work".into(),
            toplevel: "/work".into(),
            git_dir: "/work/.git".into(),
            common_dir: "/work/.git".into(),
            identity: "0".repeat(64),
            git_view: true,
        },
        observation: ChangesObservation {
            head: None,
            index: "0".repeat(64),
        },
        base: "HEAD".into(),
        git_view: true,
        entries: (0..400)
            .map(|i| ChangesEntry {
                path: format!("src/module_{i}/very_long_filename_{i}.rs"),
                state: ".M".into(),
                head_object: None,
                index_object: None,
                content: ChangesContent::Missing,
            })
            .collect(),
        truncated: false,
    };
    let huge_patch = format!(
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n{}",
        "+fn line() { println!(\"hello\"); }\n".repeat(1500)
    );
    let assembled = assemble(
        "00000000-0000-4000-8000-000000000001",
        Include::ALL,
        Some("src/lib.rs"),
        Some(Ok(tree.clone())),
        Some(Err("runner_unavailable".into())),
        Some(Ok(super::inspect::ChangesResult {
            status: status.clone(),
            diff: Some(Ok(DiffData::Text {
                patch: huge_patch.clone(),
                server_truncated: true,
                synthetic: true,
            })),
        })),
    );
    let encoded = assembled.to_string();
    assert!(
        encoded.len() <= MAX_BYTES,
        "inspect exceeded MAX_BYTES: {}",
        encoded.len()
    );
    assert_eq!(assembled["processes_error"], "runner_unavailable");
    assert_eq!(assembled["changes_truncated"], true);
    assert!(assembled["changes_more"].as_u64().unwrap() > 0);
    assert_eq!(assembled["diff_synthetic"], true);
    assert!(
        assembled["diff"]
            .as_str()
            .unwrap()
            .starts_with("--- a/src/lib.rs")
    );
    assert!(
        assembled["diff_cut"]
            .as_str()
            .unwrap()
            .contains("of at least")
    );

    // Worst-case budget stress: 4096-byte quote-heavy diff_path (8192 JSON bytes) + huge
    // agents, processes, changes and diff still satisfy `<= MAX_BYTES`.
    let quote_path = "\"".repeat(4096);
    let processes: Vec<ProcessView> = (0..100)
        .map(|i| ProcessView {
            id: format!("p{i}"),
            command: "cargo test --workspace ".repeat(8),
            owner: format!("c{i}"),
            started_at: i,
            elapsed_ms: 100,
            status: ProcessStatus::Running,
            output: String::new(),
        })
        .collect();
    let worst = assemble(
        "00000000-0000-4000-8000-000000000001",
        Include::ALL,
        Some(&quote_path),
        Some(Ok(tree)),
        Some(Ok(processes)),
        Some(Ok(super::inspect::ChangesResult {
            status,
            diff: Some(Ok(DiffData::Text {
                patch: huge_patch,
                server_truncated: true,
                synthetic: false,
            })),
        })),
    );
    assert!(
        worst.to_string().len() <= MAX_BYTES,
        "worst-case inspect exceeded MAX_BYTES: {}",
        worst.to_string().len()
    );
}
