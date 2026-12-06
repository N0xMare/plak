use super::*;
use plakous_model::{ModelJournalLocator, ModelJournalRecovery, ModelJournalRecoveryOperation};

#[derive(Clone, Copy)]
enum Cut {
    BeforeSend,
    AfterEnd,
    AfterPublication,
    Replacement,
    ToolBatch,
    Continue,
    Failure,
    Overflow,
    Retry,
    Oversized,
    Interrupted,
    LeaseInterrupted,
    Shutdown,
    Expired,
}

struct JournalModel {
    inner: Arc<ArtifactModel>,
    cut: Cut,
    ready: Notify,
    reattached: Notify,
    response: Mutex<Option<ModelResponse>>,
    recoveries: AtomicUsize,
}

impl LanguageModel for JournalModel {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Arc::clone(&self.inner).revalidate_runtime_authority(checked_at)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let prepared = Arc::clone(&self.inner).prepare_call(plan, context)?;
        let record = prepared.record().clone();
        Ok(PreparedModelCall::new(record, move |context| {
            Box::pin(async move {
                let cancellation = context.cancellation().clone();
                let fence = context.dispatch_fence().expect("deferred dispatch fence");
                let locator = ModelJournalLocator {
                    deadline_unix_ms: if matches!(self.cut, Cut::Expired) {
                        10_000
                    } else {
                        110_000
                    },
                    reference: "synthetic-transmission".to_owned(),
                    decoder: if matches!(self.cut, Cut::Oversized) {
                        "x".repeat(plakous_model::MAX_JOURNAL_DECODER_BYTES + 1)
                    } else {
                        "fixture decoder".to_owned()
                    },
                };
                let admitted = fence.acknowledge(Some(locator.clone())).await;
                assert!(admitted);
                if matches!(self.cut, Cut::Replacement) {
                    fence.permit_retry(plakous_model::ModelDispatchRetry::ProvenUnsent);
                    assert!(
                        fence
                            .acknowledge(Some(ModelJournalLocator {
                                reference: "replacement-transmission".to_owned(),
                                ..locator
                            }))
                            .await
                    );
                }
                if !matches!(self.cut, Cut::BeforeSend) {
                    let mut stream = prepared.start(context).await?;
                    while let Some(event) = stream.next().await {
                        if let ModelEvent::ResponseCompleted(response) = event? {
                            *lock_mutex(&self.response) = Some(response);
                        }
                    }
                }
                self.ready.notify_one();
                cancellation.cancelled().await;
                Err(ModelError::cancelled())
            })
        })
        .with_deferred_dispatch(true))
    }

    fn recover_round(
        self: Arc<Self>,
        _prepared: PreparedCallRecord,
        locator: ModelJournalLocator,
        cancellation: CancellationToken,
    ) -> ModelJournalRecoveryOperation {
        Box::pin(async move {
            assert_eq!(
                locator.reference,
                if matches!(self.cut, Cut::Replacement) {
                    "replacement-transmission"
                } else {
                    "synthetic-transmission"
                }
            );
            self.recoveries.fetch_add(1, Ordering::Relaxed);
            self.reattached.notify_one();
            match self.cut {
                Cut::BeforeSend => ModelJournalRecovery::Unclaimed,
                Cut::AfterEnd
                | Cut::AfterPublication
                | Cut::Replacement
                | Cut::ToolBatch
                | Cut::Continue => ModelJournalRecovery::Response(
                    Box::new(
                        lock_mutex(&self.response)
                            .clone()
                            .expect("journal terminal"),
                    ),
                    None,
                ),
                Cut::Interrupted | Cut::LeaseInterrupted => {
                    cancellation.cancelled().await;
                    ModelJournalRecovery::Unknown
                }
                Cut::Failure | Cut::Overflow | Cut::Retry => ModelJournalRecovery::Failure(
                    Box::new(ModelError::new(
                        match self.cut {
                            Cut::Failure => ModelErrorKind::Policy,
                            Cut::Overflow => ModelErrorKind::ContextLimit,
                            _ => ModelErrorKind::OutputLimit,
                        },
                        "synthetic failure with complete journal evidence",
                    )),
                    None,
                ),
                Cut::Expired | Cut::Shutdown | Cut::Oversized => {
                    panic!("closed journal was opened")
                }
            }
        })
    }
}

#[tokio::test]
async fn cold_recovery_uses_the_fenced_transmission_without_another_send() -> TestResult {
    for cut in [
        Cut::BeforeSend,
        Cut::AfterEnd,
        Cut::AfterPublication,
        Cut::Replacement,
        Cut::ToolBatch,
        Cut::Continue,
        Cut::Failure,
        Cut::Overflow,
        Cut::Retry,
        Cut::Oversized,
        Cut::Interrupted,
        Cut::LeaseInterrupted,
        Cut::Shutdown,
        Cut::Expired,
    ] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let descriptor = durable_test_descriptor("test.route")?;
        let authority = artifact_authority(&descriptor, 1)?;
        let fixture =
            ArtifactModel::new(descriptor.clone(), authority.clone(), 0, 0xE8D_000, false);
        let fixture = if matches!(cut, Cut::ToolBatch) {
            fixture.with_tool_first()
        } else {
            fixture
        };
        if matches!(cut, Cut::Continue) {
            lock_mutex(&fixture.assistant_continuation_calls).insert(0);
        }
        let model = Arc::new(JournalModel {
            inner: Arc::new(fixture),
            cut,
            ready: Notify::new(),
            reattached: Notify::new(),
            response: Mutex::new(None),
            recoveries: AtomicUsize::new(0),
        });
        let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::Active)?;
        let make_builder = || -> TestResult<AgentBuilder> {
            let configured = configured_test_model(
                model.clone(),
                descriptor.clone(),
                authority.clone(),
                &registry,
                LocalDurabilityDisposition::DurableRequired,
                ContextAdmissionRequirement::AnyBounded,
            )?;
            Ok(
                AgentBuilder::new(configured, registry.clone(), workspace.clone())
                    .request_policy(AgentRequestPolicy::new(
                        GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
                        ReasoningPolicy::Disabled,
                    ))
                    .clock(Arc::new(FixedClock::new(Timestamp::new(10, 0)?))),
            )
        };
        let store = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(
            store.clone(),
            RuntimeDurability::Required,
            NonZeroU64::new(if matches!(cut, Cut::LeaseInterrupted) {
                3
            } else {
                30
            })
            .ok_or("lease")?,
        )?;
        let agent = sessions.create("create:relay", make_builder()?).await?;
        let turn = agent.prompt("answer once").await?;
        tokio::time::timeout(Duration::from_secs(15), model.ready.notified()).await?;
        let state = lock_mutex(&store.state).clone();
        let feed = lock_mutex(&store.feed_records).clone();
        let checkpoint = agent.checkpoint();
        let provider = checkpoint
            .manifest()
            .ledger()
            .operations()
            .into_iter()
            .find(|record| matches!(record.kind(), DurableOperationKind::Provider { .. }))
            .ok_or("provider")?;
        assert!(matches!(
            provider.state(),
            DurableOperationState::Dispatched
        ));
        assert_eq!(
            provider
                .transitions()
                .last()
                .and_then(DurableOperationTransition::relay_transmission)
                .is_some(),
            !matches!(cut, Cut::Oversized),
        );
        assert_eq!(
            checkpoint.encoding_epoch(),
            if matches!(cut, Cut::Oversized) {
                39
            } else {
                40
            }
        );
        let position = checkpoint.manifest().topology();
        let source =
            DurableSessionAddress::new(position.session_id, position.branch_id, checkpoint.id());
        agent.shutdown().await?;
        drop(turn);
        {
            let mut restored = lock_mutex(&store.state);
            *restored = state;
            restored.active_lease = None;
            restored.released_lease = None;
        }
        *lock_mutex(&store.feed_records) = feed;
        let interrupt = CancellationToken::new();
        let builder = make_builder()?.with_recovery_interrupt(interrupt.clone());
        let builder = if matches!(cut, Cut::Shutdown) {
            builder.closing_effect_decision_barriers(crate::AbandonmentCause::Interrupted)
        } else {
            builder
        };
        let mut open = Box::pin(sessions.open("open:relay", source, builder));
        if matches!(cut, Cut::AfterPublication) {
            store.halt_after_accepted_commit.store(
                lock_mutex(&store.accepted_commits).len() + 1,
                Ordering::Release,
            );
            let settled = tokio::time::timeout(Duration::from_secs(10), async {
                while !store.commits_halted.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });
            tokio::select! {
                biased;
                result = settled => result?,
                result = &mut open => {
                    assert!(result.is_err());
                    assert!(store.commits_halted.load(Ordering::Acquire));
                },
            }
            drop(open);
            let checkpoint = lock_mutex(&store.accepted_commits)
                .last()
                .ok_or("published P")?
                .0
                .clone();
            assert!(matches!(
                checkpoint
                    .manifest()
                    .ledger()
                    .operation(provider.operation_id())
                    .ok_or("provider")?
                    .state(),
                DurableOperationState::Completed(_)
            ));
            {
                let mut state = lock_mutex(&store.state);
                state.active_lease = None;
                state.released_lease = None;
            }
            store.resume_commits();
            open = Box::pin(sessions.open(
                "open:relay:published",
                DurableSessionAddress::new(
                    position.session_id,
                    position.branch_id,
                    checkpoint.id(),
                ),
                make_builder()?,
            ));
        }
        if matches!(cut, Cut::Interrupted | Cut::LeaseInterrupted) {
            tokio::select! {
                result = &mut open => panic!("recovery ended early: {}", result.is_ok()),
                () = model.reattached.notified() => {
                    if matches!(cut, Cut::Interrupted) {
                        interrupt.cancel();
                    } else {
                        store.reject_renewal.store(true, Ordering::Release);
                    }
                },
            }
        }
        let DurableRuntimeOpen::Opened(reopened) = open.await? else {
            return Err("relay cut did not close on reopen".into());
        };
        assert_eq!(
            reopened
                .abandoned_turn()
                .map(crate::AbandonedTurnReport::claim),
            match cut {
                Cut::BeforeSend | Cut::ToolBatch | Cut::Continue | Cut::Overflow | Cut::Retry =>
                    Some(crate::AbandonedTurnClaim::NothingStarted),
                Cut::AfterEnd | Cut::AfterPublication | Cut::Replacement | Cut::Failure => None,
                Cut::Interrupted
                | Cut::LeaseInterrupted
                | Cut::Expired
                | Cut::Shutdown
                | Cut::Oversized => Some(crate::AbandonedTurnClaim::ModelRequest),
            }
        );
        assert_eq!(
            model.inner.calls.load(Ordering::Acquire),
            usize::from(!matches!(cut, Cut::BeforeSend))
        );
        assert_eq!(tool.dispatches.load(Ordering::Acquire), 0);
        assert_eq!(
            lock_mutex(&store.feed_records)
                .iter()
                .flat_map(crate::feed::FeedRecord::facts)
                .filter(
                    |fact| matches!(fact, crate::feed::FeedFact::OperationAdvanced {
                    operation_id, state: crate::feed::FeedOperationState::Dispatched, ..
                } if *operation_id == provider.operation_id())
                )
                .count(),
            1,
        );
        assert_eq!(
            model.recoveries.load(Ordering::Acquire),
            usize::from(!matches!(
                cut,
                Cut::Expired | Cut::Shutdown | Cut::Oversized
            ))
        );
        assert_eq!(
            lock_mutex(&store.feed_records)
                .iter()
                .flat_map(crate::feed::FeedRecord::facts)
                .filter(|fact| matches!(fact, crate::feed::FeedFact::TurnTerminal { .. }))
                .count(),
            1,
        );
        let head = reopened.checkpoint();
        assert!(matches!(
            head.manifest().lifecycle(),
            RuntimeLifecycle::Quiescent
        ));
        let record = head
            .manifest()
            .ledger()
            .operation(provider.operation_id())
            .ok_or("closed provider")?;
        let landed = record
            .transitions()
            .iter()
            .rev()
            .nth(1)
            .map(DurableOperationTransition::state);
        match cut {
            Cut::BeforeSend => assert!(matches!(
                landed,
                Some(DurableOperationState::ProvenNotDispatched(_))
            )),
            Cut::AfterEnd
            | Cut::AfterPublication
            | Cut::Replacement
            | Cut::ToolBatch
            | Cut::Continue => {
                let outcome =
                    crate::runtime::operation_record::provider_outcome(record)?.ok_or("outcome")?;
                let response = lock_mutex(&model.response);
                assert_eq!(outcome.response(), response.as_ref());
                assert_eq!(
                    outcome.usage,
                    response.as_ref().and_then(ModelResponse::usage)
                );
                if matches!(cut, Cut::ToolBatch | Cut::Continue) {
                    assert!(matches!(
                        outcome.decision,
                        crate::runtime::operation_record::RoundDecision::ToolBatch
                            | crate::runtime::operation_record::RoundDecision::Continue
                    ));
                } else {
                    for output in response.as_ref().ok_or("journal response")?.output() {
                        assert_eq!(
                            head.manifest()
                                .canonical()
                                .history()
                                .segments()
                                .iter()
                                .flat_map(HistorySegment::items)
                                .filter(|item| *item == output)
                                .count(),
                            1
                        );
                    }
                }
            }
            Cut::Failure | Cut::Overflow | Cut::Retry => {
                use crate::runtime::operation_record::RoundDecision;
                let outcome = crate::runtime::operation_record::provider_outcome(record)?
                    .ok_or("failure outcome")?;
                assert!(matches!(
                    (cut, outcome.decision),
                    (Cut::Failure, RoundDecision::FailTurn(_))
                        | (Cut::Overflow, RoundDecision::OverflowFold)
                        | (Cut::Retry, RoundDecision::RetryOutputLimit)
                ));
            }
            Cut::Interrupted
            | Cut::LeaseInterrupted
            | Cut::Expired
            | Cut::Shutdown
            | Cut::Oversized => assert!(matches!(
                landed,
                Some(DurableOperationState::OutcomeUnknown(_))
            )),
        }
        store.reject_renewal.store(false, Ordering::Release);
        reopened.shutdown().await?;
    }
    Ok(())
}
