//! A mutating call cut at each phase before its settlement reopens into the
//! recovery verdict without running its executor again.

use super::*;
use crate::runtime::durable::turn_recovery::{
    CheckpointRecoveryVerdict, checkpoint_recovery_verdict,
};

fn mutating_builder(
    workspace: Arc<WorkspacePolicy>,
    model: Arc<ArtifactModel>,
    tool: Arc<plakous_test_support::ScriptedTool>,
) -> TestResult<AgentBuilder> {
    let authority = model.authority.clone();
    let descriptor = durable_test_descriptor("test.route")?;
    let runtime_model: Arc<dyn LanguageModel> = model;
    let registry = mutating_tool_registry_over(tool)?;
    let configured = configured_test_model(
        runtime_model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    Ok(AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .tool_policy(Arc::new(AlwaysAllowPolicy))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        ))
}

/// The newest phase of the turn's one effect, when the checkpoint holds it.
fn effect_phase(checkpoint: &DriverState) -> Option<(u64, PhaseKind)> {
    checkpoint
        .ledger()
        .operations()
        .into_iter()
        .find(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
        .and_then(|record| Some((record.operation_id(), *record.phase_kinds().last()?)))
}

/// N7: for a mutating call, rows cut after each of `Prepared`, `Claimed`,
/// `Dispatched` and `Unresolved` each reopen by abandoning the turn, keep
/// every phase the cut held, and recovery invokes the executor zero times.
#[tokio::test]
async fn a_mutating_call_cut_at_each_unsettled_phase_reopens_without_running() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            1,
            9_270,
            false,
        )
        .with_tool_first(),
    );
    // The executor reports an uncertain outcome, so the live run commits
    // every unsettled phase the call can be cut at.
    let tool = Arc::new(plakous_test_support::ScriptedTool::new([
        ToolOutcome::outcome_unknown_text("uncertain write"),
    ]));
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:dispatch-fence-cuts",
            mutating_builder(
                Arc::clone(&workspace),
                Arc::clone(&model),
                Arc::clone(&tool),
            )?,
        )
        .await?;
    let _ = agent
        .prompt("run the mutating tool")
        .await?
        .result()
        .await?;
    let _ = agent.shutdown().await;
    assert_eq!(tool.captured().len(), 1, "the live turn ran the tool once");
    let mut cuts = Vec::new();
    for wanted in [
        PhaseKind::Prepared,
        PhaseKind::Claimed,
        PhaseKind::Dispatched,
        PhaseKind::Unresolved,
    ] {
        let cut = lock_mutex(&store.accepted_commits)
            .iter()
            .find_map(|(checkpoint, _)| {
                (effect_phase(checkpoint).map(|(_, phase)| phase) == Some(wanted))
                    .then(|| checkpoint.as_ref().clone())
            })
            .ok_or_else(|| format!("no live cut after {wanted:?}"))?;
        cuts.push((wanted, cut));
    }
    let model_calls = model.calls.load(Ordering::Acquire);
    // Rewinding drops later commits, so reopen the newest cut first.
    for (phase, cut) in cuts.into_iter().rev() {
        assert_eq!(
            checkpoint_recovery_verdict(&cut),
            CheckpointRecoveryVerdict::Abandon,
            "cut after {phase:?}"
        );
        let (effect, _) = effect_phase(&cut).ok_or("cut effect")?;
        store.rewind(cut.id())?;
        let reopened_tool = Arc::new(plakous_test_support::ScriptedTool::new([
            ToolOutcome::success_text("replayed"),
        ]));
        let topology = cut.topology();
        let DurableRuntimeOpen::Opened(reopened) = sessions
            .open(
                "open:dispatch-fence-cut",
                DurableSessionAddress::new(topology.session_id, topology.branch_id, cut.id()),
                mutating_builder(
                    Arc::clone(&workspace),
                    Arc::clone(&model),
                    Arc::clone(&reopened_tool),
                )?,
            )
            .await?
        else {
            return Err(format!("cut after {phase:?} did not reopen").into());
        };
        let report = reopened.abandoned_turn().ok_or("abandonment report")?;
        let started = matches!(phase, PhaseKind::Dispatched | PhaseKind::Unresolved);
        assert_eq!(report.nothing_started(), !started, "cut after {phase:?}");
        // The closure drops the closed turn's calls from the ledger, as a
        // reopen of it would; the effect's phase rows keep how it ended.
        let head = reopened.checkpoint();
        let results = committed_tool_result_texts(&head);
        assert_eq!(results.len(), 1, "cut after {phase:?}");
        let expected = if started {
            "may have acted"
        } else {
            "not started"
        };
        assert!(results[0].contains(expected), "cut after {phase:?}");
        assert!(
            head.ledger().operation(effect).is_none(),
            "cut after {phase:?}"
        );
        let closed = store
            .stored_calls(head.id())?
            .into_iter()
            .find(|record| record.operation_id() == effect)
            .ok_or("the effect was retained")?;
        assert!(closed.is_folded(), "cut after {phase:?}");
        assert!(
            !closed.phase_kinds().contains(&PhaseKind::Settled {
                not_dispatched: false
            }),
            "recovery recorded a run after {phase:?}"
        );
        let state = if started {
            crate::feed::FeedOperationState::OutcomeUnknown
        } else {
            crate::feed::FeedOperationState::ProvenNotDispatched
        };
        assert!(
            lock_mutex(&store.feed_records)
                .iter()
                .flat_map(crate::feed::FeedRecord::facts)
                .any(|fact| {
                    matches!(fact, crate::feed::FeedFact::OperationAdvanced {
                        operation_id, state: actual, ..
                    } if *operation_id == effect && *actual == state)
                }),
            "cut after {phase:?}"
        );
        let mut expected = vec![PhaseKind::Prepared];
        expected.extend(match phase {
            PhaseKind::Prepared => vec![],
            PhaseKind::Claimed => vec![PhaseKind::Claimed],
            _ => vec![PhaseKind::Claimed, PhaseKind::Dispatched],
        });
        expected.push(if started {
            PhaseKind::Unresolved
        } else {
            PhaseKind::Settled {
                not_dispatched: true,
            }
        });
        expected.push(PhaseKind::Folded);
        assert_eq!(closed.phase_kinds(), expected, "cut after {phase:?}");
        reopened.shutdown().await?;
        assert!(
            reopened_tool.captured().is_empty(),
            "recovery ran the executor after {phase:?}"
        );
        assert_eq!(tool.captured().len(), 1, "cut after {phase:?}");
        assert_eq!(model.calls.load(Ordering::Acquire), model_calls);
    }
    Ok(())
}
