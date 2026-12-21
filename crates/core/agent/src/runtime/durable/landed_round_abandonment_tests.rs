//! A landed round cut before its terminal commit.
//!
//! The root is still Dispatched and the provider attempt is Completed. The
//! recorded decision alone selects the row (spec 01 §5.5): a `ToolBatch` with
//! no batch record is `NothingStarted`, and a `Terminal` finishes the turn.

use super::super::turn_recovery::{abandoned_turn_claim, abandoned_turn_recovery_fold};
use super::*;
use crate::runtime::operation_record::typed::{AttemptEvidence, AttemptPhase, Operation};
use crate::runtime::operation_record::{ProviderOutcome, RoundDecision, is_accepted_root};

#[derive(Clone, Copy)]
pub(in crate::runtime::durable) enum ExtraCall {
    None,
    /// Harness-dispatched call with the finish the driver requires.
    LocalRequested,
    LocalDuplicateRequested,
    OversizedResponse,
}

#[tokio::test]
async fn root_turn_closure_for_test_keeps_the_landed_round_accept_set() -> TestResult {
    use super::super::turn_recovery::{RootClosure, root_turn_closure_for_test};
    for extra in [ExtraCall::None, ExtraCall::LocalRequested] {
        let cut = cut_text_turn(extra).await?;
        let closure = root_turn_closure_for_test(&cut);
        match extra {
            ExtraCall::None | ExtraCall::OversizedResponse => {
                assert!(matches!(closure?, Some(RootClosure::Complete(_))));
            }
            ExtraCall::LocalRequested => assert!(matches!(
                closure?,
                Some(RootClosure::Abandon {
                    claim: crate::AbandonedTurnClaim::NothingStarted,
                    ..
                })
            )),
            ExtraCall::LocalDuplicateRequested => assert!(closure.is_err()),
        }
    }
    for (mode, claim) in [
        (
            SessionUpdateFixtureMode::JoinedForeground,
            crate::AbandonedTurnClaim::ToolRoundCompleted,
        ),
        (
            SessionUpdateFixtureMode::Active,
            crate::AbandonedTurnClaim::RunningTool,
        ),
    ] {
        let cut = completed_tool_round_cut(mode, false, false).await?;
        assert!(matches!(
            root_turn_closure_for_test(&cut)?,
            Some(RootClosure::Abandon { claim: actual, .. }) if actual == claim
        ));
    }
    Ok(())
}

#[tokio::test]
async fn a_landed_terminal_with_oversized_output_recovers_without_replaying_it() -> TestResult {
    use super::super::turn_recovery::{RootClosure, closure_for_test, root_turn_closure_for_test};
    use crate::runtime::terminal::DurableTerminalOutcome;

    let cut = cut_text_turn(ExtraCall::OversizedResponse).await?;
    let loaded = cut;
    let Some(RootClosure::Complete(fold)) = root_turn_closure_for_test(&loaded)? else {
        return Err("oversized terminal must have a local finish".into());
    };
    let (_, terminal) = fold.synthesized.ok_or("missing synthesized terminal")?;
    let DurableTerminalOutcome::Failed(error) = terminal.outcome else {
        return Err("oversized terminal reported a different outcome".into());
    };
    assert_eq!(
        error.into_error()?.model_kind(),
        Some(ModelErrorKind::OutputLimit)
    );
    let (history, abandoned) = closure_for_test(&loaded)?;
    assert!(abandoned.is_none());
    assert!(
        history
            .segments()
            .iter()
            .all(|segment| segment.canonical_bytes().len() < 1024)
    );
    Ok(())
}

/// A completed one-round text turn, cut back to: root Dispatched, its one
/// provider attempt Completed, nothing else outstanding. Optionally the
/// recorded response also carries one tool call.
pub(in crate::runtime::durable) async fn completed_text_round_cut() -> TestResult<DriverState> {
    cut_text_turn(ExtraCall::None).await
}

pub(in crate::runtime::durable) async fn cut_text_turn(
    extra: ExtraCall,
) -> TestResult<DriverState> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(ArtifactModel::new(
        descriptor.clone(),
        artifact_authority(&descriptor, 1)?,
        0,
        0xE6C_000,
        false,
    ));
    let (registry, _) = session_update_registry(SessionUpdateFixtureMode::Active)?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:landed-round",
            session_update_builder(Arc::clone(&workspace), model, registry)?,
        )
        .await?;
    let turn = agent.prompt("answer in text").await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let completed = lock_mutex(&store.accepted_commits)
        .iter()
        .map(|(driver, _)| driver)
        .find(|stored| {
            stored.ledger().operations().iter().any(|record| {
                matches!(record.kind(), DurableOperationKind::Provider { .. }) && record.completed()
            })
        })
        .ok_or("landed provider cut")?
        .as_ref()
        .clone();
    agent.shutdown().await?;

    let records = completed.ledger().operations();
    let provider_id = records
        .iter()
        .rfind(|record| matches!(record.kind(), DurableOperationKind::Provider { .. }))
        .ok_or("provider missing")?
        .operation_id();
    let cut = records
        .into_iter()
        .map(|record| {
            let is_root = matches!(
                record.kind(),
                DurableOperationKind::Command { turn_id: Some(bound) } if *bound == turn_id
            );
            if !is_root && record.operation_id() != provider_id {
                return Ok(record.clone());
            }
            let end = record
                .phase_kinds()
                .iter()
                .position(|phase| {
                    *phase
                        == if is_root {
                            PhaseKind::Dispatched
                        } else {
                            PhaseKind::Settled {
                                not_dispatched: false,
                            }
                        }
                })
                .ok_or("cut transition missing")?;
            let cut = crate::runtime::ledger_fixtures::truncated(record, end + 1)
                .ok_or("cut transition missing")?;
            if is_root || matches!(extra, ExtraCall::None) {
                return Ok(cut);
            }
            let Operation::Attempt(mut attempt) = cut.operation().clone() else {
                return Err("provider attempt missing".into());
            };
            let Some(AttemptPhase::Settled {
                evidence: AttemptEvidence::Round(outcome),
                ..
            }) = attempt.phases.last_mut()
            else {
                return Err("provider evidence missing".into());
            };
            let response = outcome
                .response()
                .ok_or("provider response missing")?
                .clone();
            {
                let call = ToolCallBlock::new(
                    CallId::try_from(uuid::Uuid::from_u128(0xE6C_1001))?,
                    ToolName::new("probe")?,
                    ToolExecutionOwner::Local,
                    ToolCallState::Requested,
                    ToolCorrelation::default(),
                    "{}",
                )?;
                let blocks = match extra {
                    ExtraCall::OversizedResponse => vec![ContentBlock::Text(TextBlock::new(
                        "\0".repeat(3 * 1024 * 1024),
                        None,
                    )?)],
                    ExtraCall::LocalDuplicateRequested => vec![
                        ContentBlock::ToolCall(call.clone()),
                        ContentBlock::ToolCall(call),
                    ],
                    _ => vec![ContentBlock::ToolCall(call)],
                };
                let mut output = vec![ConversationItem::new(
                    EntryId::try_from(uuid::Uuid::from_u128(0xE6C_1002))?,
                    Actor::Assistant,
                    blocks,
                    Provenance::ModelOutput,
                )?];
                output.extend(response.output().iter().cloned());
                let local = matches!(
                    extra,
                    ExtraCall::LocalRequested | ExtraCall::LocalDuplicateRequested
                );
                let finish = if local {
                    FinishDetails::new(FinishReason::ToolCalls, None)
                } else {
                    response.finish().clone()
                };
                let response = ModelResponse::new(
                    output,
                    finish,
                    response.usage(),
                    response.response_id().map(str::to_owned),
                    response.plan_digest(),
                );
                **outcome = crate::runtime::operation_record::test_support::with_response(
                    ProviderOutcome::clone(outcome),
                    response,
                );
                // The live driver records a tool batch for a single local
                // call. A duplicate call never reaches a decision: its
                // response does not validate, and the fixture keeps the
                // original record to prove recovery refuses it.
                if matches!(extra, ExtraCall::LocalRequested) {
                    outcome.decision = RoundDecision::ToolBatch(
                        crate::runtime::observation::budget::ObservationBudget::new(0, None),
                    );
                }
            }
            Ok(LedgerOperation::new(Operation::Attempt(attempt)))
        })
        .collect::<TestResult<Vec<_>>>()?;
    checkpoint_with_records(&completed, turn_id, cut)
}

fn refuses_abandonment(cut: &DriverState) {
    let fold = abandoned_turn_recovery_fold(cut);
    assert!(
        fold.is_err(),
        "a round the harness would not dispatch was abandoned as {:?}",
        fold.as_ref().map(abandoned_turn_claim).ok()
    );
    assert!(!crate::runtime::checkpoint_recovers_an_abandoned_turn(cut));
}

/// The landed round asked for a local tool and nothing was prepared after it.
#[tokio::test]
async fn local_tool_request_on_a_landed_round_is_nothing_started() -> TestResult {
    let cut = cut_text_turn(ExtraCall::LocalRequested).await?;
    assert_eq!(
        abandoned_turn_claim(&abandoned_turn_recovery_fold(&cut)?),
        crate::AbandonedTurnClaim::NothingStarted
    );
    Ok(())
}

#[tokio::test]
async fn recovery_classifier_rejects_duplicate_calls_on_a_landed_round() -> TestResult {
    let cut = cut_text_turn(ExtraCall::LocalDuplicateRequested).await?;
    refuses_abandonment(&cut);
    Ok(())
}

pub(in crate::runtime::durable) async fn root_without_provider_cut(
    prepared: bool,
) -> TestResult<DriverState> {
    let cut = cut_text_turn(ExtraCall::None).await?;
    let turn_id = match cut.lifecycle() {
        RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::Turn { turn_id, .. },
            ..
        } => *turn_id,
        _ => return Err("working turn".into()),
    };
    let root = cut.ledger().operations().into_iter().find(|record| {
        matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) } if *bound == turn_id)
    }).ok_or("root")?;
    let root = if prepared {
        crate::runtime::ledger_fixtures::truncated(root, 1).ok_or("root")?
    } else {
        root.clone()
    };
    checkpoint_with_records(&cut, turn_id, vec![root])
}

#[tokio::test]
async fn recovery_dispatched_root_without_provider_is_nothing_started() -> TestResult {
    let cut = root_without_provider_cut(false).await?;
    let fold = abandoned_turn_recovery_fold(&cut)?;
    assert_eq!(
        abandoned_turn_claim(&fold),
        crate::AbandonedTurnClaim::NothingStarted
    );
    assert_eq!(fold.root, super::super::AbandonedRoot::Dispatched);
    assert_eq!(fold.provider_operations, [] as [OperationId; 0]);
    assert_eq!(fold.effect_operations, [] as [OperationId; 0]);
    Ok(())
}

#[tokio::test]
async fn recovery_prepared_admitted_root_is_abandoned_not_requeued() -> TestResult {
    let cut = root_without_provider_cut(true).await?;
    let command = cut
        .ledger()
        .commands()
        .into_iter()
        .find(|command| is_accepted_root(command))
        .ok_or("admitted root")?;
    assert_eq!(command.disposition(), DurableCommandDisposition::Accepted);
    assert!(command.turn_id().is_some());
    let fold = abandoned_turn_recovery_fold(&cut)?;
    assert_eq!(fold.root, super::super::AbandonedRoot::Prepared);
    assert_eq!(fold.command_id.as_str(), command.command_id());
    assert_eq!(
        abandoned_turn_claim(&fold),
        crate::AbandonedTurnClaim::NothingStarted
    );
    Ok(())
}

#[tokio::test]
async fn text_only_landed_round_keeps_its_recovery_rule() -> TestResult {
    refuses_abandonment(&cut_text_turn(ExtraCall::None).await?);
    Ok(())
}

#[tokio::test]
async fn operator_evidence_uses_recovery_capacity_without_appending_a_partial_exchange()
-> TestResult {
    use crate::runtime::durable::{
        DurableEffectEvidenceRecoveryOutcome, DurableEffectEvidenceRecoveryRequest,
    };
    use crate::session::rows::RowDelta;

    let directory = tempfile::tempdir()?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = ArtifactModel::new(
        descriptor.clone(),
        artifact_authority(&descriptor, 1)?,
        0,
        0xE8D_000,
        false,
    )
    .with_tool_first();
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let agent = sessions
        .create(
            "create:operator-evidence",
            session_update_builder(workspace, Arc::new(model), one_mutating_tool_registry()?)?,
        )
        .await?;
    agent.prompt("run the tool").await?.result().await?;
    agent.shutdown().await?;
    let (cut, op) = lock_mutex(&store.accepted_commits)
        .iter()
        .find_map(|(head, _)| {
            head.ledger()
                .operations()
                .into_iter()
                .find(|record| {
                    matches!(record.kind(), DurableOperationKind::Effect { .. })
                        && record.class() == OperationClass::Prepared
                })
                .map(|effect| (Arc::clone(head), effect.operation_id()))
        })
        .ok_or("prepared mutation")?;
    store.rewind(cut.id())?;
    let topology = cut.topology();
    let request = DurableEffectEvidenceRecoveryRequest::new(
        "evidence:prepared",
        DurableSessionAddress::new(topology.session_id, topology.branch_id, cut.id()),
        op,
        None,
        true,
        ToolExecutorId::new("probe.executor")?,
        ToolOutcome::success_text("confirmed")?,
    )?;
    let receipt = sessions.recover_effect_evidence(request).await?;
    assert!(matches!(
        receipt,
        DurableEffectEvidenceRecoveryOutcome::Finalized { .. }
    ));
    let commits = lock_mutex(&store.accepted_commits);
    let (head, _) = commits.last().ok_or("publication")?;
    assert_eq!(head.canonical().history(), cut.canonical().history());
    assert!(
        head.ledger()
            .operation(op)
            .ok_or("retained effect")?
            .is_folded()
    );
    let state = lock_mutex(&store.state);
    let (last, live) = state.changes.split_last().ok_or("commits")?;
    assert!(last.2.contains(&RowDelta::RecoveryAdmission));
    assert!(
        live.iter()
            .all(|(_, _, rows)| !rows.contains(&RowDelta::RecoveryAdmission))
    );
    Ok(())
}

pub(in crate::runtime::durable) async fn completed_tool_round_cut(
    mode: SessionUpdateFixtureMode,
    reopen: bool,
    completed_debt: bool,
) -> TestResult<DriverState> {
    let directory = tempfile::tempdir()?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = ArtifactModel::new(
        descriptor.clone(),
        artifact_authority(&descriptor, 1)?,
        0,
        0xE8C_000,
        false,
    )
    .with_tool_first();
    let model = Arc::new(model);
    let (registry, _) = session_update_registry(mode)?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:completed-tool-round",
            session_update_builder(workspace.clone(), model.clone(), registry.clone())?,
        )
        .await?;
    let turn = agent.prompt("run the tool then answer").await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    let cut = lock_mutex(&store.accepted_commits).iter().find_map(|(checkpoint,_)| {
        let records = checkpoint.ledger().operations();
        let providers = records.iter().filter(|record| matches!(record.kind(), DurableOperationKind::Provider { .. })).collect::<Vec<_>>();
        let effects = records.iter().filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. })).collect::<Vec<_>>();
        (providers.len() == 1 && !effects.is_empty()
            && providers.iter().chain(effects.iter()).all(|record| if completed_debt { record.completed() } else { record.is_folded() })
            && records.iter().any(|record| matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) } if *bound == turn_id)
                && record.class() == OperationClass::Dispatched))
            .then(|| checkpoint.as_ref().clone())
    }).ok_or("no live completed-tool / before-next-provider cut")?;
    agent.shutdown().await?;
    if reopen {
        let topology = cut.topology();
        let source = DurableSessionAddress {
            session_id: topology.session_id,
            branch_id: topology.branch_id,
            checkpoint_id: topology.checkpoint_id,
        };
        store.rewind(cut.id())?;
        let calls = model.calls.load(Ordering::Acquire);
        let DurableRuntimeOpen::Opened(reopened) = sessions
            .open(
                "open:completed-tool-round",
                source,
                session_update_builder(workspace, model.clone(), registry)?,
            )
            .await?
        else {
            return Err("completed tool round did not reopen".into());
        };
        let report = reopened.abandoned_turn().ok_or("abandonment report")?;
        assert_eq!(report.tool_round_completed(), !completed_debt);
        assert!(
            lock_mutex(&store.state)
                .changes
                .last()
                .ok_or("closure")?
                .2
                .contains(&crate::session::rows::RowDelta::RecoveryAdmission)
        );
        assert!(!report.nothing_started());
        let head = reopened.checkpoint();
        // The closure drops the closed turn's calls from the ledger; their
        // phase rows keep how each ended.
        let recorded = head
            .ledger()
            .operations()
            .into_iter()
            .filter(|record| record.operation().as_call().is_none())
            .cloned()
            .chain(store.stored_calls(head.id())?)
            .collect::<Vec<_>>();
        let fold = abandoned_turn_recovery_fold(&cut)?;
        assert_eq!(report.claim(), abandoned_turn_claim(&fold));
        if completed_debt {
            assert_eq!(report.claim(), crate::AbandonedTurnClaim::RunningTool);
            for record in cut.ledger().operations() {
                if record.completed() {
                    let retained = recorded
                        .iter()
                        .find(|retained| retained.operation_id() == record.operation_id())
                        .ok_or("exact debt")?;
                    // Folded keeping exactly what it recorded.
                    assert!(retained.is_folded() && retained.extends(record));
                    assert!(!retained.phase_kinds().contains(&PhaseKind::Unresolved));
                }
            }
        }
        for operation in &fold.process_operations {
            let record = recorded
                .iter()
                .find(|record| record.operation_id() == operation.0)
                .ok_or("lost process record")?;
            assert!(record.is_folded());
            assert!(record.phase_kinds().contains(&PhaseKind::Unresolved));
            assert!(report.effects().contains(&operation.0));
        }
        let before = cut.canonical().history().segments().to_vec();
        let after = head.canonical().history().segments().to_vec();
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(after.len(), before.len() + 1 + usize::from(completed_debt));
        if completed_debt {
            assert_eq!(after[before.len()].kind(), HistorySegmentKind::ToolExchange);
            for record in cut.ledger().operations() {
                if matches!(record.kind(), DurableOperationKind::Effect { .. }) {
                    assert!(report.effects().contains(&record.operation_id()));
                }
            }
        }
        let note = after
            .last()
            .ok_or("note")?
            .items()
            .iter()
            .flat_map(ConversationItem::blocks)
            .find_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text()),
                _ => None,
            })
            .ok_or("text")?;
        if completed_debt {
            assert!(note.contains("after a tool finished"), "{note}");
        } else {
            assert!(
                note.contains("tool round completed") && note.contains("before the next model"),
                "{note}"
            );
        }
        for record in cut.ledger().operations() {
            if record.is_folded() {
                assert_eq!(
                    recorded
                        .iter()
                        .find(|new| new.operation_id() == record.operation_id()),
                    Some(record)
                );
            }
        }
        assert_eq!(
            model.calls.load(Ordering::Acquire),
            calls,
            "reopen dispatched inference"
        );
        assert!(matches!(
            reopened
                .prompt("follow-up after the completed tool round")
                .await?
                .result()
                .await?
                .outcome(),
            TurnResultOutcome::Completed(_)
        ));
        reopened.shutdown().await?;
    }
    Ok(cut)
}

#[tokio::test]
async fn completed_tool_round_boundary_is_abandoned_not_nothing_started() -> TestResult {
    completed_tool_round_cut(SessionUpdateFixtureMode::JoinedForeground, true, true).await?;
    let cut =
        completed_tool_round_cut(SessionUpdateFixtureMode::JoinedForeground, true, false).await?;
    let fold = abandoned_turn_recovery_fold(&cut)?;
    assert_eq!(
        abandoned_turn_claim(&fold),
        crate::AbandonedTurnClaim::ToolRoundCompleted
    );
    assert!(crate::runtime::checkpoint_recovers_an_abandoned_turn(&cut));
    Ok(())
}

#[tokio::test]
async fn completed_tool_round_with_live_process_preserves_unknown_outcome() -> TestResult {
    let cut = completed_tool_round_cut(SessionUpdateFixtureMode::Active, true, false).await?;
    let fold = abandoned_turn_recovery_fold(&cut)?;
    assert!(fold.tool_round_completed);
    assert_ne!(fold.process_operations, [] as [OperationId; 0]);
    assert_eq!(
        abandoned_turn_claim(&fold),
        crate::AbandonedTurnClaim::RunningTool
    );
    Ok(())
}
