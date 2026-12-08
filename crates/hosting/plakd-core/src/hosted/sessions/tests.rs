#![allow(clippy::unwrap_used, reason = "unit tests")]

#[test]
fn stored_transcript_keeps_projector_keys_through_tool_updates_and_live_notices() {
    use super::projector::{Lane, RowKey};
    let mut tool = ToolItem {
        wire_operation: None,
        call_id: "call".into(),
        name: "read_file".into(),
        exposed_name: None,
        kind: plakous_host_protocol::views::ActivityKind::Tool,
        state: "running".into(),
        subject: None,
        detail: None,
        started_at_ms: None,
        finished_at_ms: None,
        parent_call_id: None,
        cell_id: None,
        wait: None,
    };
    let keys = [
        RowKey::new(7, Lane::Runtime, 2),
        RowKey::new(13, Lane::Runtime, 0),
    ];
    let mut transcript = ProductTranscript::stored(vec![
        (RowKey::TRUNCATION, TranscriptRow::Truncated),
        (keys[0], TranscriptRow::user("prompt")),
        (keys[1], TranscriptRow::Tool(tool.clone())),
    ]);
    tool.state = "succeeded".into();
    transcript.upsert_tool(&tool);
    transcript.record_notice(TranscriptRow::info(NoticeScope::Tree, "notice"));
    let items = transcript.items();
    assert_eq!(items[0].key, RowKey::new(0, Lane::Runtime, 1));
    assert_eq!(items[1].key, keys[0]);
    assert_eq!(items[2].key, keys[1]);
    assert_eq!(items[2].row, TranscriptRow::Tool(tool));
    assert!(items[3].key > keys[1]);
    assert!(items.windows(2).all(|items| items[0].key < items[1].key));
}

fn child_result(subject: &str) -> TranscriptRow {
    TranscriptRow::Tool(ToolItem {
        wire_operation: None,
        call_id: "child-result:m1".into(),
        name: "child_result".into(),
        exposed_name: None,
        kind: crate::hosted::activity::tool_activity_kind("child_result"),
        state: "done".into(),
        subject: Some(subject.into()),
        detail: None,
        started_at_ms: None,
        finished_at_ms: None,
        parent_call_id: None,
        cell_id: None,
        wait: None,
    })
}

#[test]
fn a_document_with_rows_sharing_a_call_id_keeps_every_row() {
    let lines = vec![
        TranscriptRow::user("before the carry"),
        child_result("m1 · c1 completed"),
        TranscriptRow::assistant("carried answer"),
        child_result("m1 · c2 completed"),
    ];
    let transcript = ProductTranscript::from_lines(lines.clone());
    assert_eq!(transcript.to_vec(), lines);
    assert!(
        transcript
            .items()
            .windows(2)
            .all(|items| items[0].key < items[1].key)
    );
    assert_eq!(
        ProductTranscript::from_lines(transcript.to_vec()).to_vec(),
        lines
    );
}

use super::*;

fn running_activity(call_id: &str) -> ToolItem {
    ToolItem {
        wire_operation: None,
        parent_call_id: None,
        cell_id: None,
        call_id: call_id.to_owned(),
        name: "read".to_owned(),
        exposed_name: None,
        kind: crate::hosted::activity::tool_activity_kind("read"),
        state: "running".to_owned(),
        subject: Some(format!("subject {call_id}")),
        detail: None,
        started_at_ms: Some(1),
        finished_at_ms: None,
        wait: None,
    }
}

fn tool_row(subject: String, detail: String) -> TranscriptRow {
    TranscriptRow::Tool(ToolItem {
        wire_operation: None,
        subject: Some(subject),
        detail: Some(detail),
        ..running_activity("bounded")
    })
}

/// A cut that ends exactly twenty characters into `AKIA` and seventeen
/// characters completes `\bAKIA[0-9A-Z]{16}\b` at the marker; a cut right
/// after a redacted header name leaves the ellipsis as its value. The stored
/// row is redacted and a fixed point of `bound_row` all the same.
#[test]
fn a_cut_never_completes_a_credential_shape() {
    let key = "AKIAABCDEFGHIJKLMNOPQ";
    // The subject keeps 237 bytes before its ellipsis, the detail 2,028
    // before its marker: both cuts land right after `AKIAABCDEFGHIJKLMNOP`.
    let subject = format!("{} {key} tail", "x".repeat(216));
    let detail = format!("{} {key} tail {}", "y".repeat(2_007), "z".repeat(40));
    for (subject, detail) in [
        (subject, detail),
        (
            format!("{} Cookie: abc tail", "x".repeat(228)),
            format!("{}\nCookie: abc\n{}", "y".repeat(2_019), "z".repeat(100)),
        ),
    ] {
        let once = bound_row(tool_row(subject, detail));
        assert_eq!(bound_row(once.clone()), once);
        let tool = once.as_tool().unwrap();
        for text in [tool.subject.as_deref(), tool.detail.as_deref()] {
            let text = text.unwrap();
            assert_eq!(plakous::tools::preview_redaction::text(text), text);
            assert!(!text.contains("AKIAABCDEFGHIJKLMNOP"), "{text}");
        }
        assert!(tool.subject.as_deref().unwrap().len() <= 240);
        assert!(tool.detail.as_deref().unwrap().len() <= MAX_TOOL_ACTIVITY_DETAIL_BYTES);
    }
}

fn credential() -> impl proptest::strategy::Strategy<Value = String> {
    use proptest::prelude::*;
    prop_oneof![
        "[0-9A-Z]{14,20}".prop_map(|body| format!("AKIA{body}")),
        "[A-Za-z0-9_-]{18,26}".prop_map(|body| format!("sk-{body}")),
        "[A-Za-z0-9._~+/-]{14,20}".prop_map(|body| format!("Authorization: Bearer {body}")),
        "[A-Za-z0-9._~+/-]{14,20}".prop_map(|body| format!("Bearer {body}")),
        "[A-Za-z0-9]{6,12}".prop_map(|body| format!("api_key={body}")),
        "[A-Za-z0-9]{6,12}".prop_map(|body| format!("\"password\": \"{body}\"")),
        "[A-Za-z0-9]{1,4}".prop_map(|body| format!("Cookie: {body}")),
        "[a-z0-9]{1,10}".prop_map(|body| format!("https://h/p?token={body}")),
    ]
}

/// Text whose credentials sit within a few dozen bytes of `bound`.
fn near(bound: usize) -> impl proptest::strategy::Strategy<Value = String> {
    use proptest::prelude::*;
    (
        0_usize..72,
        prop::collection::vec(
            (
                prop_oneof![Just(" "), Just("\n"), Just(":"), Just("="), Just("-")],
                credential(),
            ),
            1..4,
        ),
        "[ a-zA-Z0-9]{0,24}",
    )
        .prop_map(move |(offset, parts, tail)| {
            let mut text = "a".repeat(bound.saturating_sub(offset));
            for (separator, credential) in parts {
                text.push_str(separator);
                text.push_str(&credential);
            }
            text.push_str(&tail);
            text
        })
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

    #[test]
    fn bound_rows_are_fixed_points(
        subject in near(240),
        detail in near(MAX_TOOL_ACTIVITY_DETAIL_BYTES),
        thinking in near(MAX_THINKING_ACTIVITY_BYTES),
    ) {
        let tool = bound_row(tool_row(subject, detail));
        proptest::prop_assert_eq!(bound_row(tool.clone()), tool);
        let thinking = bound_row(TranscriptRow::Thinking(ThinkingRow {
            location_key: "0:0".to_owned(),
            text: thinking,
            elapsed_ms: None,
        }));
        proptest::prop_assert_eq!(bound_row(thinking.clone()), thinking);
    }
}

/// A stored projector row an older bound wrote is shown as this build
/// bounds it: a process row's heredoc token, kept by the subject bound
/// alone, is redacted on read. A row this build bounded is shown as stored.
#[test]
fn stored_rows_are_bounded_again_on_read() {
    use super::projector::{Lane, RowKey};
    let stale = TranscriptRow::Process(plakous_host_protocol::views::transcript::ProcessNotice {
        job_id: "p1".to_owned(),
        outcome: plakous_host_protocol::views::transcript::ProcessOutcome::Exited { code: Some(0) },
        duration_ms: Some(5),
        subject: Some(
            "gh auth login --with-token <<EOF\\nghp_abcdefghijklmnopqrstuvwxyz0123\\nEOF"
                .to_owned(),
        ),
    });
    let current = bound_row(TranscriptRow::user("kept as stored"));
    let transcript = ProductTranscript::stored(vec![
        (RowKey::new(3, Lane::Runtime, 0), stale.clone()),
        (RowKey::new(4, Lane::Runtime, 0), current.clone()),
    ]);
    let shown: Vec<TranscriptRow> = transcript
        .items()
        .iter()
        .map(|item| item.row.clone())
        .collect();
    assert_eq!(shown, vec![bound_row(stale), current]);
    let TranscriptRow::Process(process) = &shown[0] else {
        panic!("the process row keeps its kind");
    };
    let subject = process.subject.as_deref().unwrap();
    assert!(!subject.contains("ghp_"), "{subject}");
    assert!(
        subject.starts_with("gh auth login --with-token <<EOF\\n"),
        "{subject}"
    );
}

#[test]
fn a_tool_row_update_is_a_replace_addressed_by_call_id() {
    let mut transcript = ProductTranscript::default();
    for index in 0..1_000 {
        assert!(transcript.upsert_tool(&running_activity(&format!("call-{index}"))));
    }
    transcript.mark_committed();

    for index in 0..200 {
        let mut done = running_activity(&format!("call-{index}"));
        "succeeded".clone_into(&mut done.state);
        assert!(
            !transcript.upsert_tool(&done),
            "a known call id is a replace"
        );
    }
    assert_eq!(transcript.len(), 1_000);

    assert_eq!(
        transcript.tool_activity("call-150").map(|row| row.state),
        Some("succeeded".to_owned())
    );
    assert!(transcript.tool_activity("call-absent").is_none());
}

#[test]
fn a_bounded_transcript_drops_in_batches_and_keeps_call_rows_addressable() {
    let mut transcript = ProductTranscript::default();
    for index in 0..MAX_TRANSCRIPT_LINES {
        transcript.upsert_tool(&running_activity(&format!("call-{index}")));
    }
    transcript.mark_committed();
    assert_eq!(transcript.len(), MAX_TRANSCRIPT_LINES);

    transcript.append(TranscriptRow::assistant("newest"));
    let kept = MAX_TRANSCRIPT_LINES - MAX_TRANSCRIPT_LINES / 8;
    assert_eq!(transcript.len(), kept);
    assert_eq!(transcript[0], TranscriptRow::Truncated);
    assert_eq!(transcript.last(), Some(&TranscriptRow::assistant("newest")));
    let dropped = MAX_TRANSCRIPT_LINES + 1 - (kept - 1);
    assert!(transcript.tool_activity("call-0").is_none());
    let survivor = format!("call-{dropped}");
    let mut done = running_activity(&survivor);
    "succeeded".clone_into(&mut done.state);
    assert!(!transcript.upsert_tool(&done));
    assert_eq!(
        transcript.tool_activity(&survivor).map(|row| row.state),
        Some("succeeded".to_owned())
    );
    assert_eq!(transcript[1], TranscriptRow::Tool(done));

    // The next append under the bound drops nothing: batches, not churn.
    transcript.mark_committed();
    transcript.append(TranscriptRow::assistant("after"));
    assert_eq!(transcript.len(), kept + 1);
}

#[test]
fn stored_rows_rebuild_the_same_projection_and_identities() {
    let mut live = ProductTranscript::default();
    live.append(TranscriptRow::user("go"));
    live.upsert_tool(&running_activity("call-a"));
    live.append(TranscriptRow::assistant("done"));
    let rows = live
        .rows()
        .into_iter()
        .map(|(row, call_id)| (row.clone(), call_id.map(str::to_owned)))
        .collect::<Vec<_>>();
    assert_eq!(rows[1].1.as_deref(), Some("call-a"));
    let restored = ProductTranscript::from_rows(rows);
    assert_eq!(restored, live);
    assert_eq!(restored.pending_notices(), []);
    assert_eq!(
        restored.tool_activity("call-a").map(|row| row.call_id),
        Some("call-a".to_owned())
    );
}

#[test]
fn product_session_identity_has_one_canonical_spelling() {
    let exact = "018f2537-5ed2-7b11-a4b1-f009be85f101";
    assert_eq!(canonical_product_session_id(exact), Ok(exact));
    for invalid in [
        "018F2537-5ED2-7B11-A4B1-F009BE85F101",
        "018f25375ed27b11a4b1f009be85f101",
        "../018f2537-5ed2-7b11-a4b1-f009be85f101",
    ] {
        assert!(canonical_product_session_id(invalid).is_err(), "{invalid}");
    }
}
