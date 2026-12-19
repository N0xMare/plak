#![allow(clippy::unwrap_used, reason = "unit tests")]

use super::*;

#[test]
fn history_positions_do_not_shift_with_the_page() {
    let committed = committed("exec");
    let full = project_items(&committed, 0);
    assert_eq!(full.len(), 2);
    let newest = project_items(&committed[1..], 1);
    assert_eq!(newest, &full[1..]);
    assert!(
        full.windows(2)
            .all(|items| items[0].position() < items[1].position())
    );
}

use plakous_model::{
    CanonicalHistory, ConversationView, HistorySegment, HistorySegmentKind, TextBlock,
    ToolCallBlock, ToolCallState, ToolCorrelation, ToolExecutionOwner, ToolResultBlock,
    ToolResultKind, ToolResultPart, WorkingProjection,
};

fn id<T: std::str::FromStr>(value: u16) -> T
where
    T::Err: fmt::Debug,
{
    format!("00000000-0000-4000-8000-{value:012x}")
        .parse()
        .unwrap()
}

/// One committed tool exchange: a marker call with three more calls, and
/// their results.
fn committed(name: &str) -> Vec<ConversationItem> {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for index in 0..4 {
        let call_id = id(index + 1);
        let correlation = ToolCorrelation::default();
        calls.push(ContentBlock::ToolCall(
            ToolCallBlock::new(
                call_id,
                ToolName::new(if index == 0 { name } else { "read_file" }).unwrap(),
                ToolExecutionOwner::Local,
                ToolCallState::Requested,
                correlation.clone(),
                if index != 0 {
                    "{\"path\":\"src/main.rs\"}"
                } else if name == "exec" {
                    "text(await tools.read_file({path:'src/main.rs'}))"
                } else {
                    "{\"code\":\"text(await tools.read_file({path:'src/main.rs'}))\"}"
                },
            )
            .unwrap(),
        ));
        results.push(ContentBlock::ToolResult(
            ToolResultBlock::new(
                call_id,
                ToolExecutionOwner::Local,
                if index == 2 {
                    ToolResultKind::Failure
                } else {
                    ToolResultKind::Success
                },
                vec![ToolResultPart::Text(
                    TextBlock::new(
                        if index != 0 {
                            "read result"
                        } else if name == "exec" {
                            "Script running with cell ID cell-7"
                        } else {
                            "Script completed"
                        },
                        None,
                    )
                    .unwrap(),
                )],
                correlation,
            )
            .unwrap(),
        ));
    }
    let history = CanonicalHistory::new(vec![
        HistorySegment::new(
            HistorySegmentKind::ToolExchange,
            vec![
                ConversationItem::new(id(10), Actor::Assistant, calls, Provenance::ModelOutput)
                    .unwrap(),
                ConversationItem::new(id(11), Actor::Tool, results, Provenance::ToolExecution)
                    .unwrap(),
            ],
        )
        .unwrap(),
    ])
    .unwrap();
    ConversationView::from_shared(history, WorkingProjection::default())
        .items()
        .iter()
        .cloned()
        .collect()
}
