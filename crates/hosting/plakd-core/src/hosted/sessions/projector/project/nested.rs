//! The rows of the nested calls a line's Code Mode cells make. No record
//! carries them: the line reports each step of a nested call with its facts,
//! and its row sits under the row of the call that started the cell, at
//! that row's anchor, after the rows the record derived itself.

use super::{
    ActivityKind, ActivityState, BTreeMap, Lane, ProductIntents, ROUND_PROSE_ORDINAL, RowKey,
    SessionViews, TranscriptRow, bound_transcript, compose_counts_subject, counted_notices,
    put_row, settle_tool_row, tool_row,
};
use crate::hosted::cloud::tree::{NestedCallFact, NestedCallStep};

/// The first ordinal of a nested call's row at its parent's anchor: after
/// every row the record derived, before the round's prose.
const NESTED_ORDINAL: u32 = 1 << 30;

/// Applies the line's nested call `steps` and its `presentation` to `views`
/// without moving the cursor. At a root turn's `terminal`, a nested call
/// still running is interrupted: its cell cannot answer it any more. A step
/// whose parent row is gone (trimmed, or never projected) is dropped.
/// Returns the keys whose rows changed, each with whether it existed.
#[must_use]
pub fn apply_nested(
    views: &mut SessionViews,
    intents: &ProductIntents,
    steps: &[NestedCallFact],
    presentation: Option<&str>,
    terminal: bool,
) -> BTreeMap<RowKey, bool> {
    let mut touched = BTreeMap::new();
    if let Some(presentation) = presentation
        && views.state.effective_presentation.as_deref() != Some(presentation)
    {
        views.state.effective_presentation = Some(presentation.to_owned());
    }
    let mut parents = Vec::new();
    for step in steps {
        let Some(key) = nested_key(views, step, &mut touched) else {
            continue;
        };
        let Some(TranscriptRow::Tool(mut tool)) = views.rows.get(&key).cloned() else {
            continue;
        };
        let running = tool.activity_state() == ActivityState::Running;
        match &step.step {
            NestedCallStep::Sent { .. } => {
                if !running {
                    continue;
                }
                tool.started_at_ms.get_or_insert(step.at_ms);
            }
            NestedCallStep::Answered { succeeded, text } => {
                // A restored cell reports a stored answer again: the row
                // keeps the answer and the times it settled with.
                if matches!(
                    tool.activity_state(),
                    ActivityState::Succeeded | ActivityState::Failed { .. }
                ) {
                    continue;
                }
                tool.started_at_ms.get_or_insert(step.at_ms);
                tool.finished_at_ms = Some(step.at_ms);
                settle_tool_row(&mut tool, *succeeded, text, None);
            }
            NestedCallStep::Dropped => {
                if !running {
                    continue;
                }
                tool.started_at_ms.get_or_insert(step.at_ms);
                tool.finished_at_ms = Some(step.at_ms);
                "interrupted".clone_into(&mut tool.state);
            }
        }
        touched.entry(key).or_insert(true);
        put_row(views, key, TranscriptRow::Tool(tool));
        if !parents.contains(&step.parent) {
            parents.push(step.parent.clone());
        }
    }
    if terminal {
        let open: Vec<_> = views
            .rows
            .iter()
            .filter_map(|(key, row)| {
                row.as_tool()
                    .filter(|tool| {
                        tool.cell_id.is_some()
                            && tool.parent_call_id.is_some()
                            && tool.activity_state() == ActivityState::Running
                    })
                    .map(|tool| (*key, tool.clone()))
            })
            .collect();
        for (key, mut tool) in open {
            "interrupted".clone_into(&mut tool.state);
            if let Some(parent) = &tool.parent_call_id
                && !parents.contains(parent)
            {
                parents.push(parent.clone());
            }
            touched.entry(key).or_insert(true);
            put_row(views, key, TranscriptRow::Tool(tool));
        }
    }
    for parent in &parents {
        count_children(views, parent, &mut touched);
    }
    if !touched.is_empty() {
        views.state.nested_revision = views.state.nested_revision.saturating_add(1);
        bound_transcript(
            views,
            &mut touched,
            &counted_notices(intents, views.cursor.get().saturating_add(1)),
        );
    }
    touched
}

/// The key of `step`'s row, creating it under its parent's row when this
/// is the first step of the call the views hold.
fn nested_key(
    views: &mut SessionViews,
    step: &NestedCallFact,
    touched: &mut BTreeMap<RowKey, bool>,
) -> Option<RowKey> {
    let tool_key = |views: &SessionViews, call: &str| {
        views.rows.iter().find_map(|(key, row)| {
            row.as_tool()
                .filter(|tool| tool.call_id == call)
                .map(|_| *key)
        })
    };
    if let Some(key) = tool_key(views, &step.call) {
        return Some(key);
    }
    let parent = views
        .state
        .calls
        .get(&step.parent)
        .map(|call| call.key)
        .filter(|key| views.rows.contains_key(key))
        .or_else(|| tool_key(views, &step.parent))?;
    let taken = views
        .rows
        .range(
            RowKey::new(parent.anchor, Lane::Runtime, NESTED_ORDINAL)
                ..RowKey::new(parent.anchor, Lane::Runtime, ROUND_PROSE_ORDINAL),
        )
        .next_back()
        .map(|(key, _)| key.ordinal + 1);
    let key = RowKey::new(
        parent.anchor,
        Lane::Runtime,
        taken.unwrap_or(NESTED_ORDINAL),
    );
    if key.ordinal >= ROUND_PROSE_ORDINAL {
        return None;
    }
    let input = match &step.step {
        NestedCallStep::Sent { input } => Some(input.as_str()),
        _ => None,
    };
    let mut tool = tool_row(&step.call, &step.canonical, &step.tool, input);
    tool.parent_call_id = Some(step.parent.clone());
    tool.cell_id = Some(step.cell.clone());
    touched.entry(key).or_insert(false);
    put_row(views, key, TranscriptRow::Tool(tool));
    Some(key)
}

/// Counts a settled `exec` row's nested calls into its subject, as the
/// committed result of one does.
fn count_children(views: &mut SessionViews, parent: &str, touched: &mut BTreeMap<RowKey, bool>) {
    let Some((key, mut tool)) = views.rows.iter().find_map(|(key, row)| {
        row.as_tool()
            .filter(|tool| tool.call_id == parent && tool.kind == ActivityKind::Compose)
            .map(|tool| (*key, tool.clone()))
    }) else {
        return;
    };
    if tool.activity_state() == ActivityState::Running {
        return;
    }
    let mut count = 0;
    let mut failed = 0;
    for child in views.rows.values().filter_map(TranscriptRow::as_tool) {
        if child.parent_call_id.as_deref() == Some(parent) {
            count += 1;
            failed += usize::from(matches!(
                child.activity_state(),
                ActivityState::Failed { .. }
            ));
        }
    }
    let subject = Some(compose_counts_subject(count, failed, views.state.truncated));
    if tool.subject != subject {
        tool.subject = subject;
        touched.entry(key).or_insert(true);
        put_row(views, key, TranscriptRow::Tool(tool));
    }
}
