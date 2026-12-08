use serde_json::{Value, json};

use super::*;

const CALL: &str = "00000000-0000-4000-8000-0000000000c1";

fn answer(value: Value) -> CallDetail {
    serde_json::from_value::<CallDetailAnswer>(value)
        .unwrap()
        .detail()
}

fn tool(state: &str) -> Value {
    json!({"call_id": CALL, "name": "read_file", "activity_kind": "tool", "state": state,
        "subject": "/w/a.txt", "detail": "Sources:\n- Doc https://example.com/doc"})
}

fn reason(detail: &CallDetail) -> &str {
    match &detail.outcome {
        CallDetailOutcome::Unavailable { reason } => reason,
        CallDetailOutcome::Detail { .. } => panic!("expected unavailable: {detail:?}"),
    }
}

#[test]
fn a_canonical_read_wins_over_the_preview_and_keeps_the_request_keys() {
    let detail = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": null,
        "target": {"kind": "line", "line": "line:x", "preview": tool("done")},
        "canonical": {"kind": "found", "input": "{\"path\":\"a\"}",
            "output": "text\n\nSources:\n- Doc https://example.com/doc",
            "input_truncated": false, "output_truncated": true},
    }));
    assert_eq!(
        (detail.session_id.as_str(), detail.call_id.as_str()),
        ("s", CALL)
    );
    assert_eq!(detail.agent_id, None);
    let CallDetailOutcome::Detail {
        input,
        input_truncated,
        output_truncated,
        source,
        sources,
        ..
    } = detail.outcome
    else {
        panic!("expected detail");
    };
    assert_eq!(input, "{\"path\":\"a\"}");
    assert_eq!((input_truncated, output_truncated), (false, true));
    assert_eq!(source, CallDetailSource::Canonical);
    assert_eq!(sources.len(), 1);
}

#[test]
fn a_root_call_missing_from_history_falls_back_to_its_row_but_a_childs_never_does() {
    let root = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": null,
        "target": {"kind": "line", "line": "line:x", "preview": tool("done")},
        "canonical": {"kind": "absent"},
    }));
    let CallDetailOutcome::Detail {
        input,
        output,
        input_truncated,
        output_truncated,
        source,
        ..
    } = root.outcome
    else {
        panic!("expected a preview");
    };
    // A finished row: the subject stands in for the input, the detail is the result.
    assert_eq!(input, "/w/a.txt");
    assert!(output.starts_with("Sources:"));
    assert_eq!(
        (input_truncated, output_truncated, source),
        (true, true, CallDetailSource::Preview)
    );

    let running = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": null,
        "target": {"kind": "line", "line": "line:x", "preview": tool("running")},
        "canonical": null,
    }));
    assert!(matches!(
        running.outcome,
        CallDetailOutcome::Detail { ref input, ref output, .. }
            if input.starts_with("Sources:") && output.is_empty()
    ));

    let child = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": "c1",
        "target": {"kind": "line", "line": "line:c", "preview": tool("done")},
        "canonical": {"kind": "absent"},
    }));
    assert_eq!(child.agent_id.as_deref(), Some("c1"));
    assert_eq!(reason(&child), NOT_IN_CHILD);
    let root = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": null,
        "target": {"kind": "line", "line": "line:x", "preview": null},
        "canonical": {"kind": "absent"},
    }));
    assert_eq!(reason(&root), NOT_IN_SESSION);
}

#[test]
fn targets_and_failed_reads_are_unavailable_with_bounded_reasons() {
    let not_child = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": "nope",
        "target": serde_json::to_value(CallTarget::not_a_child()).unwrap(),
        "canonical": null,
    }));
    assert_eq!(reason(&not_child), NOT_A_CHILD);
    let gone = answer(json!({"session_id": "s", "call_id": CALL, "agent_id": null,
        "target": null, "canonical": null}));
    assert!(reason(&gone).contains("no longer available"));
    let failed = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": "c1",
        "target": {"kind": "line", "line": "line:c", "preview": null},
        "canonical": {"kind": "failed", "reason": "é".repeat(400)},
    }));
    assert!(reason(&failed).len() <= MAX_REASON_BYTES);
}

#[test]
fn clipping_marks_only_the_cut_side_and_keeps_utf8() {
    let mut detail = answer(json!({
        "session_id": "s", "call_id": CALL, "agent_id": null,
        "target": {"kind": "line", "line": "line:x", "preview": null},
        "canonical": {"kind": "found", "input": "é".repeat(10), "output": "ok",
            "input_truncated": false, "output_truncated": false},
    }));
    clip_detail(&mut detail, 5);
    let CallDetailOutcome::Detail {
        input,
        output,
        input_truncated,
        output_truncated,
        ..
    } = &detail.outcome
    else {
        panic!("expected detail");
    };
    assert_eq!((input.as_str(), output.as_str()), ("éé", "ok"));
    assert_eq!((*input_truncated, *output_truncated), (true, false));
    withdraw(&mut detail, "too large");
    assert_eq!(reason(&detail), "too large");
}
