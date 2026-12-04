//! Child projection uses the product feed reducer, without root intents.

use std::collections::HashMap;
use std::sync::Arc;

use plakous::sessions::feed::{FeedCursor, FeedLocator, FeedPage, FeedPageRequest, FeedSeq};
use plakous::sessions::{AgentSessions, SessionLocator, SessionTranscriptSource};
use plakous_host_protocol::views::ProcessView;
use plakous_host_protocol::views::presentation::{MAX_PRESENTATION_BYTES, MAX_SNAPSHOT_ROWS};
use plakous_host_protocol::views::transcript::{Lane, RowKey, TranscriptItem};

use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::sessions::projector::{
    self, ChildProjectionCommit, ProductIntents, SessionViews, TranscriptPart, ViewWrites,
    transcript_cell_id, transcript_tail,
};

/// A durably bound node to resolve before writing any rows.
#[derive(Clone)]
pub(in crate::hosted::runtime) struct SelectedChild {
    pub tree: String,
    pub node: String,
    pub store: Arc<dyn SessionRecordStore>,
}

/// Fold through the checkpoint captured with the child's live observation
/// cursor, never through a later checkpoint merely because the feed has it.
pub(in crate::hosted::runtime) async fn project(
    sessions: &AgentSessions,
    source: &SessionTranscriptSource,
    selected: Option<&SelectedChild>,
    processes: &[ProcessView],
    task_tools: bool,
) -> Result<Vec<TranscriptItem>, String> {
    let locator = source.locator();
    for _ in 0..2 {
        let saved = if let Some(selected) = selected {
            let selected = selected.clone();
            tokio::task::spawn_blocking(move || {
                selected
                    .store
                    .load_child_projection(&selected.tree, &selected.node, locator)
            })
            .await
            .map_err(|_| "could not read child projection".to_owned())??
        } else {
            None
        };
        let before = saved
            .as_ref()
            .map_or_else(SessionViews::empty, |(_, views)| views.clone());
        if before.projected_locator(None) == Some(locator) && before.state.history_through.is_none()
        {
            if let (Some(selected), Some((id, _))) = (selected, &saved) {
                if let Some(items) = indexed(selected, id.clone(), locator, before.cursor).await? {
                    return Ok(items);
                }
                continue;
            }
            return Ok(rows(before));
        }
        let views = fold(sessions, source, before.clone(), processes, task_tools).await?;
        let source = source.clone();
        let views = tokio::task::spawn_blocking(move || seed_composition_facts(&source, views))
            .await
            .map_err(|_| "could not seed exact child composition facts".to_owned())?;
        if let (Some(selected), Some((id, _))) = (selected, saved) {
            let store = Arc::clone(&selected.store);
            let writes = ViewWrites::between(&before, &views);
            let state = views.state.clone();
            let destination = id.clone();
            let outcome = match tokio::task::spawn_blocking(move || {
                store.commit_child_projection(&destination, locator, &writes, &state)
            })
            .await
            .map_err(|_| "could not commit child projection".to_owned())?
            {
                Ok(outcome) => outcome,
                Err(error)
                    if matches!(
                        error.refusal(),
                        Some(
                            crate::hosted::error::StoreRefusal::Busy
                                | crate::hosted::error::StoreRefusal::StorageFull
                        )
                    ) =>
                {
                    return Ok(rows(views));
                }
                Err(error) => return Err(error.to_string()),
            };
            if outcome == ChildProjectionCommit::Withheld {
                return Ok(rows(views));
            }
            if outcome == ChildProjectionCommit::Applied
                && let Some(items) = indexed(selected, id, locator, views.cursor).await?
            {
                return Ok(items);
            }
            continue;
        }
        return Ok(rows(views));
    }
    Err("selected child projection changed during capture".into())
}

#[derive(Default)]
struct CompositionFact<'a> {
    parent: Option<String>,
    cell: Option<String>,
    arguments: Option<&'a str>,
    nested_result: Option<(bool, &'a str)>,
}

// The exact canonical tail exposes marker/continuation ownership and
// bounded nested results missing from feed operations. Supply those inputs
// to rows already folded by the feed; this never creates a second row.
fn seed_composition_facts(
    source: &SessionTranscriptSource,
    mut views: SessionViews,
) -> SessionViews {
    use crate::hosted::runtime::events::compose_counts_subject;
    use crate::hosted::runtime::settle_tool_row;
    use crate::hosted::sessions::TranscriptRow;
    use plakous_host_protocol::views::presentation::{ActivityKind, ActivityState};
    if !views
        .rows
        .values()
        .any(|row| matches!(row, TranscriptRow::Tool(_)))
    {
        return views;
    }
    let tail = source.tail(
        super::super::agent_transcript::MAX_AGENT_TRANSCRIPT_ITEMS,
        MAX_PRESENTATION_BYTES,
    );
    let mut facts: HashMap<String, CompositionFact<'_>> = HashMap::new();
    for part in transcript_tail(&tail)
        .into_iter()
        .flat_map(|item| item.parts)
    {
        let (id, lineage, owner, arguments, result) = match part {
            TranscriptPart::Call {
                call_id,
                lineage,
                composition_owner,
                observation,
                ..
            } => (
                call_id,
                lineage,
                composition_owner,
                Some(observation.arguments_preview()),
                None,
            ),
            TranscriptPart::Result {
                call_id,
                lineage,
                succeeded,
                preview,
                ..
            } => (
                call_id,
                lineage,
                None,
                None,
                lineage
                    .nested_ordinal()
                    .is_some()
                    .then_some((succeeded, preview)),
            ),
            _ => continue,
        };
        let fact = facts.entry(id).or_default();
        if let Some(owner) = owner.or_else(|| lineage.parent_call_id().map(|id| id.to_string())) {
            fact.parent = Some(owner);
        }
        if let Some(observed) = transcript_cell_id(lineage) {
            fact.cell = Some(observed);
        }
        if arguments.is_some() {
            fact.arguments = arguments;
        }
        if result.is_some() {
            fact.nested_result = result;
        }
    }
    let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
    for row in views.rows.values_mut() {
        let TranscriptRow::Tool(tool) = row else {
            continue;
        };
        if let Some(fact) = facts.remove(&tool.call_id) {
            if fact.parent.is_some() {
                tool.parent_call_id = fact.parent;
            }
            if fact.cell.is_some() {
                tool.cell_id = fact.cell;
            }
            if let Some((succeeded, preview)) = fact.nested_result {
                // Rebuild from the exact argument observation so applying
                // this seed at a later head cannot append the result twice.
                tool.detail = crate::hosted::activity::tool_detail_text_for(
                    &tool.name,
                    tool.exposed_name.as_deref(),
                    fact.arguments,
                    None,
                );
                settle_tool_row(tool, succeeded, preview, None);
            }
        }
        if let Some(parent) = &tool.parent_call_id {
            let (total, failed) = counts.entry(parent.clone()).or_default();
            *total += 1;
            *failed += usize::from(matches!(
                tool.activity_state(),
                ActivityState::Failed { .. }
            ));
        }
    }
    for row in views.rows.values_mut() {
        if let TranscriptRow::Tool(tool) = row
            && tool.kind == ActivityKind::Compose
            && let Some((total, failed)) = counts.get(&tool.call_id)
        {
            tool.subject = Some(compose_counts_subject(
                *total,
                *failed,
                views.state.truncated,
            ));
        }
    }
    views
}

async fn indexed(
    selected: &SelectedChild,
    id: String,
    locator: SessionLocator,
    cursor: FeedSeq,
) -> Result<Option<Vec<TranscriptItem>>, String> {
    use crate::hosted::sessions::TranscriptRow;

    let store = Arc::clone(&selected.store);
    let Some(mut items) =
        tokio::task::spawn_blocking(move || store.child_transcript_at(&id, locator, cursor))
            .await
            .map_err(|_| "child viewport read did not complete".to_owned())??
    else {
        return Ok(None);
    };
    let mut truncated = false;
    items.retain(|item| {
        if matches!(item.row, TranscriptRow::Truncated) {
            truncated = true;
            false
        } else {
            true
        }
    });
    Ok(Some(super::super::agent_transcript::bound_items(
        items,
        truncated,
        MAX_SNAPSHOT_ROWS,
        MAX_PRESENTATION_BYTES,
    )))
}

async fn fold(
    sessions: &AgentSessions,
    source: &SessionTranscriptSource,
    mut views: SessionViews,
    processes: &[ProcessView],
    task_tools: bool,
) -> Result<SessionViews, String> {
    let locator = source.locator();
    let runtime = locator.session_id();
    let branch = locator.branch_id();
    if views.state.lineage.is_empty() {
        views.state.lineage = super::seed_lineage(sessions, runtime, branch)
            .await
            .map_err(|error| error.to_string())?;
    }
    let intents = ProductIntents::default();
    for _ in 0..super::MAX_PASS_PAGES {
        match sessions
            .feed_page(FeedPageRequest::after(FeedCursor::new(
                runtime,
                views.cursor,
            )))
            .await
            .map_err(|error| error.to_string())?
        {
            FeedPage::Records {
                mut records,
                retained_from,
                ..
            } => {
                if records.is_empty() {
                    break;
                }
                let through = if let Some(through) = views.state.history_through {
                    records
                        .iter()
                        .position(|record| record.header().seq.get() == through)
                } else {
                    records.iter().position(|record| {
                        record.header().branch_id == branch
                            && projector::record_checkpoint(record) == Some(locator.checkpoint_id())
                    })
                };
                if let Some(through) = through {
                    records.truncate(through + 1);
                }
                views = projector::run(sessions, views, &intents, &records)
                    .await
                    .map_err(|error| error.to_string())?
                    .views;
                views.state.observe_retained_from(retained_from.get());
                if through.is_some() && views.projected_locator(None) == Some(locator) {
                    return Ok(views);
                }
                if through.is_some() {
                    return Err("child feed does not describe the captured checkpoint".into());
                }
            }
            FeedPage::BehindRetention {
                retained_from,
                tail,
                heads,
            } => {
                if !heads.contains(&locator) {
                    return Err("child history retention moved during capture".into());
                }
                let mut seed = projector::rebuild_behind_retention(
                    views.state.lineage,
                    runtime,
                    retained_from,
                    tail,
                    FeedLocator {
                        session_id: runtime,
                        branch_id: branch,
                        checkpoint_id: locator.checkpoint_id(),
                    },
                    &[],
                );
                // The canonical continuation is explicitly anchored to the
                // retained window; no attachment runs a second normal fold.
                for (ordinal, item) in
                    super::super::agent_transcript::items_from_source(source, processes, task_tools)
                        .into_iter()
                        .filter(|item| item.key != RowKey::TRUNCATION)
                        .enumerate()
                {
                    seed.rows.insert(
                        RowKey::new(
                            tail.get(),
                            Lane::Runtime,
                            u32::try_from(ordinal).unwrap_or(u32::MAX),
                        ),
                        item.row,
                    );
                }
                seed.cursor = FeedSeq::new(retained_from.get().saturating_sub(1));
                views = seed;
            }
            _ => return Err("unknown child feed page".into()),
        }
    }
    Err("child feed does not reach the captured checkpoint".into())
}

fn rows(views: SessionViews) -> Vec<TranscriptItem> {
    super::super::agent_transcript::bound_items(
        views
            .rows
            .into_iter()
            .filter(|(key, _)| *key != RowKey::TRUNCATION)
            .map(|(key, row)| TranscriptItem { key, row })
            .collect(),
        views.state.truncated,
        MAX_SNAPSHOT_ROWS,
        MAX_PRESENTATION_BYTES,
    )
}
