//! Segment-count pressure and the segment refusal below the checkpoint bound.
//!
//! A session of small turns reaches the checkpoint's history-segment bound long
//! before any token trigger. Each test seeds a durable session whose genesis
//! already holds the segment count under test, so no test drives a thousand
//! turns.
use super::fence_compaction::compaction_workflow_count;
use super::*;
use crate::{MAX_RUNTIME_RECORDS, SEGMENT_PRESSURE_SEGMENTS, SEGMENT_REFUSAL_SEGMENTS};

/// A window no seeded history here comes near, so only the segment count acts.
const CEILING: u64 = 4_000_000;

/// `segments` alternating one-line user and assistant groups.
fn small_turns(segments: usize, entry_base: u128) -> TestResult<CanonicalHistory> {
    let mut groups = Vec::with_capacity(segments);
    for index in 0..segments {
        let (actor, provenance, kind) = if index % 2 == 0 {
            (
                Actor::User,
                Provenance::UserInput,
                HistorySegmentKind::RecentIntent,
            )
        } else {
            (
                Actor::Assistant,
                Provenance::ModelOutput,
                HistorySegmentKind::Conversation,
            )
        };
        let entry = EntryId::try_from(uuid::Uuid::from_u128(entry_base + u128::try_from(index)?))?;
        groups.push(HistorySegment::new(
            kind,
            vec![ConversationItem::new(
                entry,
                actor,
                vec![ContentBlock::Text(TextBlock::new(
                    format!("small turn {index}"),
                    None,
                )?)],
                provenance,
            )?],
        )?);
    }
    Ok(CanonicalHistory::new(groups)?)
}

struct Seeded {
    sessions: DurableSessionRuntime,
    agent: Agent,
    model: Arc<ArtifactModel>,
    workspace: Arc<WorkspacePolicy>,
    _directory: tempfile::TempDir,
}

/// What a seeded session runs on.
struct Route {
    compaction: bool,
    tool_rounds: &'static [usize],
    facet: bool,
    ceiling: u64,
}

impl Route {
    const fn new(compaction: bool, tool_rounds: &'static [usize]) -> Self {
        Self {
            compaction,
            tool_rounds,
            facet: false,
            ceiling: CEILING,
        }
    }
}

/// A durable session seeded with `segments` small-turn groups.
async fn seeded(
    name: &str,
    segments: usize,
    compaction: bool,
    tool_rounds: &'static [usize],
) -> TestResult<Seeded> {
    seeded_on(name, segments, Route::new(compaction, tool_rounds)).await
}

async fn seeded_on(name: &str, segments: usize, route: Route) -> TestResult<Seeded> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = placeholder_fixture(
        Arc::clone(&workspace),
        0x5e6_0000,
        route.ceiling,
        &[200; 16],
        route.tool_rounds,
        route.facet,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    model.script_tool_rounds_around_compactions();
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store.clone(),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let agent = sessions
        .create_seeded(
            name,
            builder.with_scheduled_compaction_enabled(route.compaction),
            small_turns(segments, 0x5e6_0000_0000)?,
        )
        .await?;
    assert_eq!(head_segments(&agent.checkpoint()), segments);
    Ok(Seeded {
        sessions,
        agent,
        model,
        workspace,
        _directory: directory,
    })
}

/// Reopens `head` on `sessions` with compaction disabled.
async fn reopen(
    sessions: &DurableSessionRuntime,
    workspace: &Arc<WorkspacePolicy>,
    head: &RuntimeCheckpoint,
    name: &str,
) -> TestResult<(Agent, Arc<ArtifactModel>)> {
    let topology = head.manifest().topology();
    let (builder, model) = placeholder_fixture(
        Arc::clone(workspace),
        0x5e7_0000,
        CEILING,
        &[],
        &[],
        false,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open(
            name,
            DurableSessionAddress::new(
                topology.session_id,
                topology.branch_id,
                topology.checkpoint_id,
            ),
            builder.with_scheduled_compaction_enabled(false),
        )
        .await?
    else {
        return Err(format!("{name}: the session did not reopen").into());
    };
    Ok((reopened, model))
}

/// The export precondition: a quiescent head with no unsettled job.
fn assert_exportable(checkpoint: &RuntimeCheckpoint) {
    assert_quiescent(checkpoint);
    assert!(
        checkpoint
            .manifest()
            .jobs()
            .rows()
            .iter()
            .all(|row| row.terminal.is_some())
    );
}

fn head_segments(checkpoint: &RuntimeCheckpoint) -> usize {
    checkpoint.manifest().canonical().history().segments().len()
}

fn assert_quiescent(checkpoint: &RuntimeCheckpoint) {
    assert!(matches!(
        checkpoint.manifest().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
}

/// The typed refusal: a context-limit failure with the Compact remedy whose
/// message names the remedy for the session's compaction setting.
fn assert_segment_refusal(result: &TurnResult, compaction: bool) {
    let TurnResultOutcome::Failed(error) = result.outcome() else {
        panic!("expected the segment refusal, got {:?}", result.outcome());
    };
    assert_eq!(error.model_kind(), Some(ModelErrorKind::ContextLimit));
    assert!(
        error
            .message()
            .contains(&format!("{SEGMENT_REFUSAL_SEGMENTS}-segment limit")),
        "{error:?}"
    );
    let remedy = if compaction {
        "compact the session or fork from an earlier checkpoint"
    } else {
        "compact the session, or enable scheduled compaction"
    };
    assert!(error.message().contains(remedy), "{error:?}");
    assert_eq!(
        result.context_overflow_remedy(),
        Some(crate::ContextOverflowRemedy::Compact)
    );
    assert_quiescent(result.checkpoint());
}

/// At the pressure threshold the idle-side turn fence pays for one fold even
/// though the history is far below the token trigger; one segment below it
/// pays nothing.
async fn segment_pressure_at(segments: usize) -> TestResult {
    let fold = segments >= SEGMENT_PRESSURE_SEGMENTS;
    let seeded = seeded("segment-pressure:admission", segments, true, &[]).await?;
    let result = seeded.agent.prompt("one more").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{segments}: {:?}",
        result.outcome()
    );
    assert_eq!(
        seeded.model.paid_compaction_calls.load(Ordering::Acquire),
        usize::from(fold),
        "{segments}"
    );
    assert_eq!(
        compaction_workflow_count(result.checkpoint()),
        usize::from(fold)
    );
    if fold {
        assert!(head_segments(result.checkpoint()) < 16, "{segments}");
    } else {
        assert_eq!(head_segments(result.checkpoint()), segments + 2);
    }
    seeded.agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn segment_pressure_folds_below_the_token_trigger() -> TestResult {
    segment_pressure_at(SEGMENT_PRESSURE_SEGMENTS).await
}

#[tokio::test]
async fn no_fold_one_segment_under_the_pressure_threshold() -> TestResult {
    segment_pressure_at(SEGMENT_PRESSURE_SEGMENTS - 1).await
}

/// A native successor keeps every newest user message its token budget
/// admits, so a segment-pressure pass on a native route uses the harness cut.
#[tokio::test]
async fn segment_pressure_uses_the_harness_cut_on_a_native_route() -> TestResult {
    let seeded = seeded_on(
        "segment-pressure:native",
        SEGMENT_PRESSURE_SEGMENTS,
        Route {
            facet: true,
            ..Route::new(true, &[])
        },
    )
    .await?;
    let result = seeded.agent.prompt("one more").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(
        seeded.model.paid_compaction_calls.load(Ordering::Acquire),
        1
    );
    let strategy = result
        .checkpoint()
        .manifest()
        .canonical()
        .context()
        .compaction_provenance()
        .ok_or("provenance")?
        .strategy();
    assert_eq!(strategy, RuntimeCompactionStrategy::SemanticSummaryPrefixV1);
    assert!(head_segments(result.checkpoint()) < 16);
    seeded.agent.shutdown().await?;
    Ok(())
}

/// A turn that crosses the threshold with a tool group folds at the
/// tool-group fence and continues on the successor.
#[tokio::test]
async fn segment_refusal_without_compaction_leaves_the_head_reopenable() -> TestResult {
    let seeded = seeded(
        "segment-refusal:disabled",
        SEGMENT_REFUSAL_SEGMENTS,
        false,
        &[],
    )
    .await?;
    for attempt in 0..3 {
        let result = seeded
            .agent
            .prompt(format!("refused {attempt}"))
            .await?
            .result()
            .await?;
        assert_segment_refusal(&result, false);
        assert_eq!(head_segments(result.checkpoint()), SEGMENT_REFUSAL_SEGMENTS);
    }
    assert_eq!(seeded.model.calls.load(Ordering::Acquire), 0);
    let source = seeded.agent.checkpoint();
    assert_exportable(&source);
    seeded.agent.shutdown().await?;
    let (reopened, model) = reopen(
        &seeded.sessions,
        &seeded.workspace,
        &source,
        "open:segment-refusal",
    )
    .await?;
    assert_quiescent(&reopened.checkpoint());
    assert_segment_refusal(
        &reopened.prompt("still refused").await?.result().await?,
        false,
    );
    let (compact_builder, compact_model) = placeholder_fixture(
        Arc::clone(&seeded.workspace),
        0x5e8_0000,
        CEILING,
        &[],
        &[],
        false,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let head = reopened.checkpoint();
    let outcome = reopened
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            "compact:segment-refusal".to_owned(),
            reopened.session_id(),
            reopened.branch_id(),
            head.id(),
            AgentCompactionReason::Manual,
            compact_builder,
        ))
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(
        matches!(outcome, AgentCompactSessionOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        compact_model.paid_compaction_calls.load(Ordering::Acquire),
        1
    );
    assert!(head_segments(&reopened.checkpoint()) < 16);
    let result = reopened.prompt("relieved").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    reopened.shutdown().await?;
    Ok(())
}

/// A turn whose tool group reaches the limit is refused before its next
/// round: the terminal appends its note under the bound, and the next turn is
/// refused without growing the head.
/// turn is refused before its prompt appends and the head stays put.
async fn head_at_the_checkpoint_bound(segments: usize, compaction: bool) -> TestResult {
    let seeded = seeded("segment-bound:full", segments, compaction, &[]).await?;
    let result = seeded.agent.prompt("at the bound").await?.result().await?;
    if compaction {
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "{segments}: {:?}",
            result.outcome()
        );
        assert_eq!(
            seeded.model.paid_compaction_calls.load(Ordering::Acquire),
            1
        );
        assert!(head_segments(result.checkpoint()) < 16);
    } else {
        assert_segment_refusal(&result, false);
        assert_eq!(head_segments(result.checkpoint()), segments);
        assert_eq!(seeded.model.calls.load(Ordering::Acquire), 0);
    }
    seeded.agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_head_one_under_the_checkpoint_bound_compacts() -> TestResult {
    head_at_the_checkpoint_bound(MAX_RUNTIME_RECORDS - 1, true).await
}

#[tokio::test]
async fn a_head_one_under_the_checkpoint_bound_refuses_cleanly() -> TestResult {
    head_at_the_checkpoint_bound(MAX_RUNTIME_RECORDS - 1, false).await
}

#[tokio::test]
async fn a_head_at_the_checkpoint_bound_compacts() -> TestResult {
    head_at_the_checkpoint_bound(MAX_RUNTIME_RECORDS, true).await
}

#[tokio::test]
async fn a_head_at_the_checkpoint_bound_refuses_cleanly() -> TestResult {
    head_at_the_checkpoint_bound(MAX_RUNTIME_RECORDS, false).await
}

#[tokio::test]
async fn segment_pressure_folds_at_the_tool_group_fence() -> TestResult {
    let seeded = seeded(
        "segment-pressure:tool-group",
        SEGMENT_PRESSURE_SEGMENTS - 2,
        true,
        &[0],
    )
    .await?;
    let result = seeded.agent.prompt("probe once").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.model_rounds(), 2);
    // Prompt then the tool group reached the threshold; the fold ran between
    // the two ordinary rounds.
    assert_eq!(*lock_mutex(&seeded.model.paid_compaction_rounds), vec![1]);
    assert_eq!(compaction_workflow_count(result.checkpoint()), 1);
    assert!(head_segments(result.checkpoint()) < 16);
    seeded.agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn segment_refusal_stops_the_next_round_of_a_running_turn() -> TestResult {
    let seeded = seeded(
        "segment-refusal:mid-turn",
        SEGMENT_REFUSAL_SEGMENTS - 1,
        false,
        &[0],
    )
    .await?;
    let result = seeded.agent.prompt("probe once").await?.result().await?;
    assert_segment_refusal(&result, false);
    assert_eq!(seeded.model.calls.load(Ordering::Acquire), 1);
    // Prompt, tool group and the failure note.
    let ended = head_segments(result.checkpoint());
    assert_eq!(ended, SEGMENT_REFUSAL_SEGMENTS + 2);
    assert!(ended < MAX_RUNTIME_RECORDS);
    let again = seeded.agent.prompt("refused").await?.result().await?;
    assert_segment_refusal(&again, false);
    assert_eq!(head_segments(again.checkpoint()), ended);
    let source = seeded.agent.checkpoint();
    assert_exportable(&source);
    seeded.agent.shutdown().await?;
    let (reopened, model) = reopen(
        &seeded.sessions,
        &seeded.workspace,
        &source,
        "open:segment-refusal:mid-turn",
    )
    .await?;
    assert_exportable(&reopened.checkpoint());
    assert_eq!(head_segments(&reopened.checkpoint()), ended);
    assert_segment_refusal(&reopened.prompt("refused").await?.result().await?, false);
    assert_eq!(model.calls.load(Ordering::Acquire), 0);
    reopened.shutdown().await?;
    Ok(())
}
