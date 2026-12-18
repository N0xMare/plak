use super::*;

/// A tool's detail under a name no route classifies as process control.
fn render(arguments: Option<&str>, result: Option<&str>) -> Option<String> {
    tool_detail_text_for("generic_tool", None, arguments, result)
}

#[test]
fn review4_probe_compact_process_detail_keeps_non_process_facts() {
    for arguments in [
        r#"{"session_id":"abc","query":"find the bug"}"#,
        r#"{"id":"42","timeout_ms":3000,"url":"https://example.test/read"}"#,
    ] {
        let detail = tool_detail_text_for("mcp__search__query", None, Some(arguments), None)
            .expect("MCP detail");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&detail).expect("rendered JSON"),
            serde_json::from_str::<serde_json::Value>(arguments).expect("argument JSON")
        );
        assert_eq!(
            render(Some(arguments), None).expect("generic detail"),
            detail
        );
    }
    assert_eq!(
        render(Some(r#"{"task_id":"t-9"}"#), None).as_deref(),
        Some("t-9")
    );
    let result = r#"{"session_id":1,"status":"exited","exit_code":3}"#;
    let detail = tool_detail_text_for("process_session_poll", None, None, Some(result))
        .expect("process result");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&detail).expect("rendered JSON"),
        serde_json::from_str::<serde_json::Value>(result).expect("result JSON")
    );
    let detail = tool_detail_text_for(
        "process_session_write",
        None,
        Some(r#"{"session_id":1,"input":"\u0003","max_output_bytes":4096}"#),
        Some(result),
    )
    .expect("combined detail");
    assert!(detail.starts_with(r#"{"input":"\u0003","session_id":1}"#));
    assert!(
        detail.contains("status") && detail.contains("exited") && detail.contains("exit_code"),
        "{detail}"
    );
    assert!(!detail.contains("max_output_bytes"));
}

#[test]
fn shell_results_render_as_command_output_and_status() {
    let detail = render(
        Some(r#"{"command":"cargo test"}"#),
        Some(r#"{"stdout":"one\ntwo\n","stderr":"warning: slow","exit_code":2}"#),
    )
    .expect("shell projection");
    assert_eq!(detail, "$ cargo test\none\ntwo\nwarning: slow\nexit 2");
}

#[test]
fn a_process_that_ran_and_failed_is_named_by_how_it_ended() {
    assert_eq!(
        process_failure("{\n  \"exit_code\": 101,\n  \"output\": \"error\"\n}").as_deref(),
        Some("exit 101")
    );
    assert_eq!(process_failure(r#"{"exit_code":0,"output":"ok"}"#), None);
    assert_eq!(
        process_failure(r#"{"status":"timed_out","output":"partial"}"#).as_deref(),
        Some("timed out")
    );
    assert_eq!(
        process_failure(r#"{"result":"compiling\n[exit 2]"}"#).as_deref(),
        Some("exit 2")
    );
    assert_eq!(
        process_failure("partial output\n[timed out after 300s]").as_deref(),
        Some("timed out")
    );
    assert_eq!(
        process_failure("[killed: output limit]").as_deref(),
        Some("output limit")
    );
    // A plan snapshot's `status` is not a process status.
    assert_eq!(process_failure(r#"{"status":"failed","items":[]}"#), None);
    assert_eq!(process_failure("plain text"), None);
}

/// A process call that returned with its command still running does not
/// read `succeeded`, yet reads as finished, not as running or failed.
#[test]
fn a_call_that_left_its_process_running_is_not_a_success() {
    use crate::hosted::projection_text::completed_tool_state;
    use plakd_wire_types::views::presentation::ActivityState;

    let yielded = r#"{"cursor":0,"exit_code":null,"output":"","session_id":3,"status":"running"}"#;
    let state = completed_tool_state("exec_command", Some((true, yielded)));
    assert_eq!(state, "done:backgrounded");
    let row: plakd_wire_types::views::transcript::ToolItem =
        serde_json::from_value(serde_json::json!({"call_id": "c", "name": "exec_command",
            "activity_kind": "process", "state": state}))
        .expect("tool row");
    assert_eq!(row.activity_state(), ActivityState::Succeeded);
    let leftover = r#"{"exit_code":0,"output":"","session_id":3,"status":"leftover"}"#;
    assert_eq!(
        completed_tool_state("exec_command", Some((true, leftover))),
        "done:backgrounded"
    );
    let exited = r#"{"exit_code":0,"output":"late","session_id":null,"status":"exited"}"#;
    assert_eq!(
        completed_tool_state("exec_command", Some((true, exited))),
        "succeeded"
    );
    // A plan snapshot's `status` is not a process status.
    assert_eq!(
        completed_tool_state("exec_command", Some((true, r#"{"status":"running"}"#))),
        "succeeded"
    );
    // The presented shapes the model saw, as the transcript records them:
    // Claude's background start, Codex's and pi's, and Grok's.
    for presented in [
        r#"{"session_id":3,"output":"Command running in background with ID: 3."}"#,
        r#"{"session_id":3,"output":""}"#,
        r#"{"task_id":"p3","output":""}"#,
    ] {
        assert_eq!(
            completed_tool_state("exec_command", Some((true, presented))),
            "done:backgrounded",
            "{presented}"
        );
    }
    for (presented, state) in [
        (r#"{"exit_code":0,"output":"late"}"#, "succeeded"),
        (r#"{"output":"late"}"#, "succeeded"),
        (
            r#"{"exit_code":0,"session_id":3,"status":"leftover","output":""}"#,
            "done:backgrounded",
        ),
        (
            r#"{"status":"terminated","output":"[killed]"}"#,
            "failed:terminated",
        ),
    ] {
        assert_eq!(
            completed_tool_state("exec_command", Some((true, presented))),
            state,
            "{presented}"
        );
    }
}

#[test]
fn successful_shell_results_omit_the_exit_line() {
    let detail = render(
        None,
        Some(r#"{"command":"pwd","stdout":"/tmp","exit_code":0}"#),
    )
    .expect("shell projection");
    assert_eq!(detail, "$ pwd\n/tmp");
}

#[test]
fn file_reads_render_as_content_lines() {
    let detail = render(
        Some(r#"{"path":"src/main.rs"}"#),
        Some(r#"{"path":"src/main.rs","content":"fn main() {}\n"}"#),
    )
    .expect("file projection");
    assert!(detail.ends_with("fn main() {}"), "unexpected: {detail}");
    assert!(!detail.contains("\\n"), "literal escape survived: {detail}");
}

#[test]
fn generic_json_is_pretty_printed_with_real_newlines() {
    let detail =
        render(None, Some(r#"{"summary":"first\nsecond","count":2}"#)).expect("generic projection");
    assert!(!detail.contains("\\n"), "literal escape survived: {detail}");
    assert!(detail.contains("first\n"), "unexpected: {detail}");
    assert!(detail.contains("second"), "unexpected: {detail}");
    assert!(detail.contains("\"count\": 2"), "unexpected: {detail}");
}

/// A multi-line string keeps its own indentation exactly: each line gets
/// the indentation of the JSON line it started on and nothing more.
#[test]
fn multi_line_arguments_are_not_cumulatively_reindented() {
    let detail = render(
        Some(
            r#"{"file_path":"calc.py","new_string":"def div(a, b):\n    # true division\n    return a / b\n"}"#,
        ),
        None,
    )
    .expect("generic projection");
    assert!(
        detail.contains(
            "\"new_string\": \"def div(a, b):\n      # true division\n      return a / b\n  \""
        ),
        "unexpected: {detail}"
    );
}

#[test]
fn plain_text_previews_and_empty_previews_pass_through() {
    assert_eq!(
        render(None, Some("already human text\n")),
        Some("already human text".to_owned())
    );
    assert_eq!(render(Some("   "), Some("")), None);
}

#[test]
fn json_string_results_lose_their_quotes() {
    assert_eq!(
        render(None, Some(r#""line one\nline two""#)),
        Some("line one\nline two".to_owned())
    );
}

/// The `apply_patch` and `wait` previews rendered as `{"patch": …}` and
/// `{"terminate": false, "yield_time_ms": 30000}` dumps (§5.7).
#[test]
fn edit_and_wait_previews_render_as_text_not_json() {
    let patch = "*** Begin Patch\n*** Update File: notes.txt\n@@\n-BETA\n+beta\n*** End Patch";
    let arguments = serde_json::json!({ "patch": patch }).to_string();
    let result = serde_json::json!({ "result": "changed_files=1" }).to_string();
    assert_eq!(
        render(Some(&arguments), Some(&result)),
        Some(format!("{patch}\n\nchanged_files=1"))
    );
    let wait = serde_json::json!({
        "cell_id": "1",
        "max_tokens": "[redacted]",
        "terminate": false,
        "yield_time_ms": 30000,
    })
    .to_string();
    assert_eq!(
        render(Some(&wait), None),
        Some("wait cell 1 · yield up to 30000 ms".to_owned())
    );
    let terminate = serde_json::json!({ "cell_id": 1, "terminate": true }).to_string();
    assert_eq!(
        render(Some(&terminate), None),
        Some("wait cell 1 · terminate".to_owned())
    );
    // A two-field object is not a "single string" and still pretty-prints.
    let two = serde_json::json!({ "a": "x", "b": "y" }).to_string();
    assert!(render(Some(&two), None).unwrap().contains("\"a\": \"x\""));
}

#[test]
fn plan_payloads_render_as_bullets_not_json() {
    let arguments = serde_json::json!({
        "merge": true,
        "todos": [
            {"id": "a", "content": "wrap thoughts", "status": "completed"},
            {"id": "b", "content": "rail groups", "status": "in_progress"},
            {"id": "c", "content": "fence json", "status": "pending"}
        ]
    })
    .to_string();
    let detail = render(Some(&arguments), None).expect("plan projection");
    assert_eq!(
        detail,
        "- [completed] wrap thoughts\n- [in_progress] rail groups\n- [pending] fence json"
    );

    let snapshot = "revision=3\n- [completed] wrap thoughts\n- [in_progress] rail groups\n- [pending] fence json\n";
    let combined = render(Some(&arguments), Some(snapshot)).expect("merged plan");
    assert_eq!(combined, detail, "the snapshot wins over the write payload");
    assert!(!combined.contains("\"todos\""), "{combined}");
    assert!(!combined.contains("revision="), "{combined}");
}
