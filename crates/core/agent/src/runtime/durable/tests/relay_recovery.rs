use super::*;
use plakous_model::{ModelJournalLocator, ModelJournalRecovery, ModelJournalRecoveryOperation};

#[derive(Clone, Copy)]
enum Cut {
    BeforeSend,
    AfterEnd,
    ToolBatch,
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
                let admitted = context
                    .dispatch_fence()
                    .expect("deferred dispatch fence")
                    .acknowledge(Some(ModelJournalLocator {
                        deadline_unix_ms: if matches!(self.cut, Cut::Expired) {
                            10_000
                        } else {
                            110_000
                        },
                        reference: "synthetic-transmission".to_owned(),
                        decoder: String::new(),
                    }))
                    .await;
                assert!(admitted);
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
            assert_eq!(locator.reference, "synthetic-transmission");
            self.recoveries.fetch_add(1, Ordering::Relaxed);
            self.reattached.notify_one();
            match self.cut {
                Cut::BeforeSend => ModelJournalRecovery::Unclaimed,
                Cut::AfterEnd | Cut::ToolBatch => ModelJournalRecovery::Response(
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
                Cut::Expired | Cut::Shutdown => panic!("closed journal was opened"),
            }
        })
    }
}

#[tokio::test]
async fn cold_recovery_uses_the_fenced_transmission_without_another_send() -> TestResult {
    for cut in [
        Cut::BeforeSend,
        Cut::AfterEnd,
        Cut::ToolBatch,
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
        assert!(
            provider
                .transitions()
                .last()
                .and_then(DurableOperationTransition::relay_transmission)
                .is_some()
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
        let open = sessions.open("open:relay", source, builder);
        tokio::pin!(open);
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
                Cut::BeforeSend | Cut::ToolBatch => Some(crate::AbandonedTurnClaim::NothingStarted),
                Cut::AfterEnd => None,
                Cut::Interrupted | Cut::LeaseInterrupted | Cut::Expired | Cut::Shutdown =>
                    Some(crate::AbandonedTurnClaim::ModelRequest),
            }
        );
        assert_eq!(
            model.inner.calls.load(Ordering::Acquire),
            usize::from(!matches!(cut, Cut::BeforeSend))
        );
        assert_eq!(tool.dispatches.load(Ordering::Acquire), 0);
        assert_eq!(
            model.recoveries.load(Ordering::Acquire),
            usize::from(!matches!(cut, Cut::Expired | Cut::Shutdown))
        );
        assert_eq!(
            lock_mutex(&store.feed_records)
                .iter()
                .flat_map(|record| record.facts())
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
            Cut::AfterEnd | Cut::ToolBatch => {
                let outcome =
                    crate::runtime::operation_record::provider_outcome(record)?.ok_or("outcome")?;
                let response = lock_mutex(&model.response);
                assert_eq!(outcome.response(), response.as_ref());
                assert_eq!(
                    outcome.usage,
                    response.as_ref().and_then(ModelResponse::usage)
                );
                if matches!(cut, Cut::ToolBatch) {
                    assert!(matches!(
                        outcome.decision,
                        crate::runtime::operation_record::RoundDecision::ToolBatch
                    ));
                }
            }
            Cut::Interrupted | Cut::LeaseInterrupted | Cut::Expired | Cut::Shutdown => assert!(
                matches!(landed, Some(DurableOperationState::OutcomeUnknown(_)))
            ),
        }
        store.reject_renewal.store(false, Ordering::Release);
        reopened.shutdown().await?;
    }
    Ok(())
}
