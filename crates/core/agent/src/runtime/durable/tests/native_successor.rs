//! Native compaction successors: newest whole groups under the retained
//! budget, no covered harness note, and the tail-less fallback.

use super::*;
use crate::runtime::compaction::continuation::is_covered_harness_note;
use crate::runtime::compaction::fold::{NativeSuccessorShape, native_compaction_successor};

fn text_segment(kind: HistorySegmentKind, entry: u128, text: &str) -> TestResult<HistorySegment> {
    Ok(HistorySegment::new(
        kind,
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(entry))?,
            Actor::User,
            vec![ContentBlock::Text(TextBlock::new(text, None)?)],
            Provenance::UserInput,
        )?],
    )?)
}

fn tool_exchange(base: u128, output: &str) -> TestResult<HistorySegment> {
    let call_id = CallId::try_from(uuid::Uuid::from_u128(base))?;
    let correlation = ToolCorrelation::default();
    Ok(HistorySegment::new(
        HistorySegmentKind::ToolExchange,
        vec![
            ConversationItem::new(
                EntryId::try_from(uuid::Uuid::from_u128(base + 1))?,
                Actor::Assistant,
                vec![ContentBlock::ToolCall(ToolCallBlock::new(
                    call_id,
                    ToolName::new("read")?,
                    ToolExecutionOwner::Local,
                    ToolCallState::Requested,
                    correlation.clone(),
                    "{}",
                )?)],
                Provenance::ModelOutput,
            )?,
            ConversationItem::new(
                EntryId::try_from(uuid::Uuid::from_u128(base + 2))?,
                Actor::Tool,
                vec![ContentBlock::ToolResult(ToolResultBlock::new(
                    call_id,
                    ToolExecutionOwner::Local,
                    ToolResultKind::Success,
                    vec![ToolResultPart::Text(TextBlock::new(output, None)?)],
                    correlation,
                )?)],
                Provenance::ToolExecution,
            )?,
        ],
    )?)
}

fn summary_segment(entry: u128) -> TestResult<HistorySegment> {
    Ok(HistorySegment::new(
        HistorySegmentKind::Compaction,
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(entry))?,
            Actor::Assistant,
            vec![ContentBlock::Compaction(CompactionBlock::new(
                "native ciphertext summary",
            )?)],
            Provenance::ModelOutput,
        )?],
    )?)
}

fn harness_note(entry: u128, text: &str) -> TestResult<HistorySegment> {
    Ok(
        crate::runtime::compaction::placeholder::harness_note_segment(
            EntryId::try_from(uuid::Uuid::from_u128(entry))?,
            text.to_owned(),
        )?,
    )
}

#[test]
fn native_compaction_successor_keeps_newest_users_under_retained_budget() -> TestResult {
    // 256 000 bytes is 64 000 tokens: the older group alone exhausts the
    // retained budget, so only the newest group survives.
    let older = text_segment(HistorySegmentKind::Conversation, 11, &"o".repeat(256_000))?;
    let newer = text_segment(HistorySegmentKind::RecentIntent, 12, "keep newest")?;
    let source = CanonicalHistory::new(vec![older.clone(), newer.clone()])?;
    let summary = summary_segment(13)?;
    let successor =
        native_compaction_successor(&source, summary.clone(), NativeSuccessorShape::WithoutTail)?
            .ok_or("tail-less native successor")?;
    let kept = successor.segments().to_vec();
    assert_eq!(kept.len(), 2);
    assert!(kept[0].shares_storage_with(&newer));
    assert_eq!(kept[1].identity(), summary.identity());
    assert!(
        !kept
            .iter()
            .any(|segment| segment.shares_storage_with(&older))
    );
    Ok(())
}

#[test]
fn a_native_successor_retains_no_harness_note_and_spends_no_budget_on_one() -> TestResult {
    // 200 000 bytes is 50 000 tokens: it fits the 64 000-token retained
    // budget alone, but not after a 25 000-token harness note.
    let older = text_segment(HistorySegmentKind::Conversation, 231, &"o".repeat(200_000))?;
    let intent = text_segment(HistorySegmentKind::RecentIntent, 232, "grow it")?;
    let source = CanonicalHistory::new(vec![
        older.clone(),
        intent.clone(),
        tool_exchange(240, "one")?,
        harness_note(233, &format!("PLAN\n{}", "p".repeat(100_000)))?,
        harness_note(234, "a placeholder pass removed two results")?,
        tool_exchange(250, "two")?,
    ])?;
    let summary = summary_segment(235)?;
    for shape in [
        NativeSuccessorShape::WithTail(131_072),
        NativeSuccessorShape::WithoutTail,
    ] {
        let successor = native_compaction_successor(&source, summary.clone(), shape)?
            .ok_or("native successor")?;
        let kept = successor.segments().to_vec();
        assert!(kept[0].shares_storage_with(&older), "{shape:?}");
        assert!(kept[1].shares_storage_with(&intent), "{shape:?}");
        assert_eq!(kept[2].identity(), summary.identity(), "{shape:?}");
        assert!(!kept.iter().any(is_covered_harness_note), "{shape:?}");
    }
    Ok(())
}

#[tokio::test]
async fn native_tail_that_does_not_shrink_falls_back_to_the_same_item() -> TestResult {
    // Dropping the small older batch does not pay for the item plus the large
    // current batch, so the with-tail successor does not shrink; the
    // tail-less successor from the same item does, without another dispatch.
    const ENTRY_BASE: u128 = 373_000;
    const BODIES: [usize; 2] = [2_000, 20_000];
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store.clone(),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let (builder, _model) = placeholder_fixture(
        workspace.clone(),
        ENTRY_BASE,
        40_000,
        &BODIES,
        &[0, 2],
        true,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let agent = sessions
        .create(
            "create:native-tail-nonshrinking",
            builder.with_scheduled_compaction_enabled(false),
        )
        .await?;
    for turn in 0..BODIES.len() {
        let result = agent
            .prompt(format!("read page {turn}"))
            .await?
            .result()
            .await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let operation = "compact:native-tail-nonshrinking";
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    let identity = DurableCompactionIdentity::new(operation, source)?;
    let (compact_builder, compact_model) = placeholder_fixture(
        workspace,
        ENTRY_BASE + 5_000,
        40_000,
        &[],
        &[],
        true,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    compact_model.make_compaction_success_non_shrinking(10_000);
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            operation.to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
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
    let published = store.load_checkpoint(identity.success_checkpoint).await?;
    let context = published.checkpoint().manifest().canonical().context();
    let provenance = context
        .compaction_provenance()
        .ok_or("native compaction provenance")?;
    assert_eq!(
        provenance.strategy(),
        RuntimeCompactionStrategy::NativeResponsesTriggerV1
    );
    assert_eq!(provenance.trailing_segment_count(), 0);
    let segments = published
        .checkpoint()
        .manifest()
        .canonical()
        .history()
        .segments();
    assert_eq!(
        segments.iter().last().map(HistorySegment::kind),
        Some(HistorySegmentKind::Compaction)
    );
    assert!(matches!(
        sessions.compaction_receipt(operation, source).await?,
        DurableCompactionReceipt::Compacted { .. }
    ));
    agent.shutdown().await?;
    Ok(())
}
