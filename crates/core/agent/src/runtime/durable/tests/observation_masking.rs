//! Stage 1 of automatic compaction: batched, offline observation masking.
//!
//! Probe bodies count about one fixture token per byte, and a 40,000-token
//! window schedules compaction at 35,648 tokens, so Stage 1 aims at 26,736.

use super::placeholders::{placeholder_bodies, placeholder_fixture, placeholder_harness_notes};
use super::*;
use crate::runtime::compaction::instruction::SUMMARY_RETRIEVAL_FOOTER;

const WINDOW: u64 = 40_000;
/// The prompt waiting behind the host's scheduled compaction.
const PENDING_PROMPT: &str = "pending ";
const PENDING_REPEATS: usize = 1_000;
/// The head and the pending prompt hold about 36.0k tokens, over the
/// 35,648 trigger; four masked 6 KB results land both under 26,736.
const STAGE_ONE_MASKED: usize = 4;

/// The probe results, oldest first, with the original text each still holds.
fn tool_results(history: &CanonicalHistory) -> Vec<(CallId, String)> {
    history
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => match result.parts() {
                [ToolResultPart::Text(text)] => Some((result.call_id(), text.text().to_owned())),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn summary_text(history: &CanonicalHistory) -> Option<String> {
    history
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .find_map(|block| match block {
            ContentBlock::Compaction(summary) => Some(summary.summary().to_owned()),
            _ => None,
        })
}

/// Asserts the oldest `masked` results are placeholders naming their call,
/// arguments, size and retrieval, and every other result is whole.
fn assert_oldest_masked(history: &CanonicalHistory, bodies: &[usize], masked: usize) {
    let results = tool_results(history);
    assert_eq!(results.len(), bodies.len());
    for (index, ((call_id, text), bytes)) in results.iter().zip(bodies).enumerate() {
        if index < masked {
            for expected in [
                "tool: probe\n".to_owned(),
                "arguments: {}\n".to_owned(),
                format!("call_id: {call_id}\n"),
                format!("removed_bytes: {bytes}\n"),
                "Inspect the original by call_id if session history tools are available".to_owned(),
            ] {
                assert!(
                    text.contains(&expected),
                    "result {index}: {expected:?} missing from {text}"
                );
            }
        } else {
            assert!(
                text.len() == *bytes && text.bytes().all(|byte| byte == b'x'),
                "result {index} must stay whole: {} of {bytes} bytes",
                text.len()
            );
        }
    }
}

/// One long tool turn crosses an 84 % trigger (33,600 tokens), well below
/// capacity as a pricing cliff is, at its 14th result. The occupancy fence
/// masks the oldest cold results once, lands below 75 % of the trigger with
/// no paid call, and the turn runs on to its end.
#[tokio::test]
async fn a_long_tool_turn_masks_cold_results_once_mid_turn_without_a_paid_fold() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let bodies: Vec<usize> = [6_000; 8].into_iter().chain([1_200; 12]).collect();
    let rounds: Vec<usize> = (0..bodies.len()).collect();
    let (builder, model) = placeholder_fixture(
        workspace,
        120_000,
        WINDOW,
        &bodies,
        &rounds,
        false,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    let agent = builder
        .compaction_trigger_percent(Some(Arc::new(|| Some(84))))
        .build()?;
    let mut turn = agent.prompt("read every file").await?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    let mut committed = 0;
    let mut replaced = Vec::new();
    loop {
        match events.recv().await?.kind() {
            AgentEventKind::CompactionFinished { outcome, .. } => {
                committed += usize::from(*outcome == CompactionEventOutcome::Committed);
            }
            AgentEventKind::ToolResultsReplaced {
                results,
                tokens_before,
                tokens_after,
                ..
            } => replaced.push((*results, *tokens_before, *tokens_after)),
            AgentEventKind::TurnCompleted { .. } | AgentEventKind::TurnFailed { .. } => break,
            _ => {}
        }
    }
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(result.tool_calls(), bodies.len());
    assert_eq!(committed, 1, "one batched pass for the whole turn");
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 0);
    assert!(model.observed_compaction_contexts().is_empty());
    let [(masked, before, after)] = replaced[..] else {
        panic!("one Stage 1 pass: {replaced:?}");
    };
    // At the 14th result the head holds about 34.1k tokens. Three 6 KB
    // results leave it near 25.9k, above 25,200; four is the shallowest
    // landing depth.
    assert_eq!(masked, 4);
    assert!(before > 33_600 && after <= 25_200, "{before} -> {after}");
    let checkpoint = agent.checkpoint();
    let history = checkpoint.manifest().canonical().history();
    assert_oldest_masked(history, &bodies, masked as usize);
    assert!(
        placeholder_harness_notes(history).is_empty(),
        "Stage 1 leaves no rescue note"
    );
    agent.shutdown().await?;
    Ok(())
}

/// Two quiescent turns whose head is above 75 % of the trigger but below it:
/// six cold 6 KB results, then ten 1.2 KB results in the hot tail.
async fn quiescent_head_below_the_trigger(
    sessions: &DurableSessionRuntime,
    workspace: Arc<WorkspacePolicy>,
) -> TestResult<(Agent, Vec<usize>, Arc<ArtifactModel>)> {
    let bodies: Vec<usize> = [6_000; 6].into_iter().chain([1_200; 10]).collect();
    let rounds: Vec<usize> = (0..bodies.len()).collect();
    let (builder, model) = placeholder_fixture(
        workspace,
        121_000,
        WINDOW,
        &bodies,
        &rounds,
        false,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let agent = sessions
        .create("create:observation-masking", builder)
        .await?;
    for prompt in ["read every file", "thanks"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let checkpoint = agent.checkpoint();
    let history = checkpoint.manifest().canonical().history();
    // Masking is batched at the trigger: every result above the 1 KiB floor
    // and outside the hot tail is eligible, yet nothing is masked per call.
    assert_eq!(
        crate::runtime::compaction::placeholder::collect_observation_candidates(history).len(),
        6
    );
    assert_oldest_masked(history, &bodies, 0);
    assert!(summary_text(history).is_none(), "no compaction ran");
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 0);
    Ok((agent, bodies, model))
}

fn compaction_builder(
    workspace: Arc<WorkspacePolicy>,
) -> TestResult<(AgentBuilder, Arc<ArtifactModel>)> {
    placeholder_fixture(
        workspace,
        122_000,
        WINDOW,
        &[],
        &[],
        false,
        LocalDurabilityDisposition::DurableRequired,
    )
}

fn durable_sessions() -> TestResult<DurableSessionRuntime> {
    Ok(DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?)
}

/// The host's scheduled compaction with a prompt waiting: the head alone is
/// below the trigger, but with the prompt it crosses it. Stage 1 masks until
/// both fit under the target, with no paid call, and the receipt replays.
#[tokio::test]
async fn scheduled_compaction_commits_stage_one_without_a_paid_call() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = durable_sessions()?;
    let (agent, bodies, _) = quiescent_head_below_the_trigger(&sessions, workspace.clone()).await?;
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    let (builder, compact_model) = compaction_builder(workspace)?;
    let operation = "compact:stage-one";
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::with_pending_user_input(
            operation.to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Scheduled,
            Some(PENDING_PROMPT.repeat(PENDING_REPEATS).into()),
            builder,
        ))
        .await
        .map_err(|error| format!("{error:?}"))?;
    let AgentCompactSessionOutcome::Compacted { target, .. } = outcome else {
        panic!("Stage 1 must commit: {outcome:?}");
    };
    assert_eq!(
        compact_model.paid_compaction_calls.load(Ordering::Acquire),
        0
    );
    assert!(compact_model.observed_compaction_contexts().is_empty());
    let checkpoint = agent.checkpoint();
    let history = checkpoint.manifest().canonical().history();
    assert_oldest_masked(history, &bodies, STAGE_ONE_MASKED);
    assert_eq!(
        summary_text(history).as_deref(),
        Some(plakous_model::PLACEHOLDER_NOTICE_LINE)
    );
    assert_eq!(
        sessions.compaction_receipt(operation, source).await?,
        DurableCompactionReceipt::Compacted {
            source,
            target: DurableSessionAddress::new(source.session_id, source.branch_id, target),
        }
    );
    agent.shutdown().await?;
    Ok(())
}

/// Stage 1 is batched at the trigger. An explicit compaction asks for a
/// summary, and a scheduled one whose head is below the trigger masks
/// nothing: both pay for the fold straight away, and the summary points back.
#[tokio::test]
async fn manual_and_below_trigger_compaction_run_the_paid_fold_directly() -> TestResult {
    for reason in [
        AgentCompactionReason::Manual,
        AgentCompactionReason::Scheduled,
    ] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let sessions = durable_sessions()?;
        let (agent, _, _) = quiescent_head_below_the_trigger(&sessions, workspace.clone()).await?;
        let source = agent.checkpoint();
        let topology = source.manifest().topology();
        let (builder, compact_model) = compaction_builder(workspace)?;
        let outcome = agent
            .session_endpoint()
            .compact_session(AgentCompactSessionRequest::new(
                format!("compact:{reason:?}"),
                topology.session_id,
                topology.branch_id,
                topology.checkpoint_id,
                reason,
                builder,
            ))
            .await
            .map_err(|error| format!("{error:?}"))?;
        assert!(
            matches!(outcome, AgentCompactSessionOutcome::Compacted { .. }),
            "{reason:?}"
        );
        assert_eq!(
            compact_model.paid_compaction_calls.load(Ordering::Acquire),
            1,
            "{reason:?}"
        );
        let checkpoint = agent.checkpoint();
        let history = checkpoint.manifest().canonical().history();
        assert!(
            placeholder_bodies(history).is_empty(),
            "{reason:?} masks nothing"
        );
        let summary = summary_text(history).ok_or("the fold publishes a summary")?;
        assert!(
            summary.ends_with(&format!("\n{SUMMARY_RETRIEVAL_FOOTER}")),
            "{summary}"
        );
        agent.shutdown().await?;
    }
    Ok(())
}

/// A provider refusal is not the trigger: its one overflow recovery pays for
/// the fold rather than sizing a mask by the meter the refusal contradicted.
#[tokio::test]
async fn provider_overflow_skips_stage_one_for_the_paid_fold() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = durable_sessions()?;
    let (agent, _, model) = quiescent_head_below_the_trigger(&sessions, workspace).await?;
    model
        .overflow_once_at_call
        .store(model.calls.load(Ordering::Acquire), Ordering::Release);
    let result = agent.prompt("one more question").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(
        model.overflow_once_at_call.load(Ordering::Acquire),
        usize::MAX
    );
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 1);
    let checkpoint = agent.checkpoint();
    let history = checkpoint.manifest().canonical().history();
    assert!(
        placeholder_bodies(history).is_empty(),
        "the overflow recovery skips Stage 1"
    );
    let summary = summary_text(history).ok_or("the fold publishes a summary")?;
    assert!(
        summary.ends_with(&format!("\n{SUMMARY_RETRIEVAL_FOOTER}")),
        "{summary}"
    );
    agent.shutdown().await?;
    Ok(())
}

/// When the head is mostly prose, masking every cold result still misses
/// the target, so Stage 1 publishes nothing and the paid fold runs.
#[tokio::test]
async fn prose_heavy_history_escalates_to_the_paid_fold() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let bodies = [1_500; 14];
    // The opening turn answers in the first call; the tool turn follows.
    let rounds: Vec<usize> = (1..=bodies.len()).collect();
    let (builder, model) = placeholder_fixture(
        workspace,
        123_000,
        WINDOW,
        &bodies,
        &rounds,
        false,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    let agent = builder.build()?;
    for prompt in ["older intent ".repeat(3_000), "read every file".to_owned()] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 1);
    let checkpoint = agent.checkpoint();
    let history = checkpoint.manifest().canonical().history();
    assert!(
        placeholder_bodies(history).is_empty(),
        "Stage 1 publishes nothing it cannot land"
    );
    let summary = summary_text(history).ok_or("the fold publishes a summary")?;
    assert!(
        summary.ends_with(&format!("\n{SUMMARY_RETRIEVAL_FOOTER}")),
        "{summary}"
    );
    agent.shutdown().await?;
    Ok(())
}
