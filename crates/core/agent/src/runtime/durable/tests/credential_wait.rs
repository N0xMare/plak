//! A credential wait parks the request undispatched and ends only by login,
//! cancellation, shutdown or an operator interrupt.

use super::*;
use plakous_model::RuntimeModelAuthorityError;

/// Parks every round after its first preparation until a login, which then
/// names another account.
struct ParkedRoot {
    inner: Arc<ArtifactModel>,
    prepared: AtomicBool,
    login: Notify,
    other_account: AtomicBool,
    stall: bool,
}

impl LanguageModel for ParkedRoot {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move {
            if self.other_account.load(Ordering::Acquire) {
                return Err(RuntimeModelAuthorityError::AccountChanged);
            }
            if self.prepared.load(Ordering::Acquire) {
                if self.stall {
                    return std::future::pending().await;
                }
                return Err(RuntimeModelAuthorityError::AwaitingCredential);
            }
            Arc::clone(&self.inner)
                .revalidate_runtime_authority(checked_at)
                .await
        })
    }

    fn wait_for_runtime_authority(
        self: Arc<Self>,
    ) -> plakous_model::RuntimeModelAuthorityWaitOperation {
        Box::pin(async move {
            self.login.notified().await;
            self.other_account.store(true, Ordering::Release);
            Ok(())
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let prepared = Arc::clone(&self.inner).prepare_call(plan, context)?;
        self.prepared.store(true, Ordering::Release);
        Ok(prepared)
    }
}

#[tokio::test]
async fn a_parked_root_ends_on_cancel_shutdown_or_another_account_without_dispatch() -> TestResult {
    #[derive(Clone, Copy, Debug)]
    enum EndWait {
        Cancel,
        Shutdown,
        DifferentAccount,
        Timeout,
    }
    for end in [
        EndWait::Cancel,
        EndWait::Shutdown,
        EndWait::DifferentAccount,
        EndWait::Timeout,
    ] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let descriptor = durable_test_descriptor("test.route")?;
        let inner = Arc::new(ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 2)?,
            0,
            91_000,
            false,
        ));
        let parked = Arc::new(ParkedRoot {
            inner: Arc::clone(&inner),
            prepared: AtomicBool::new(false),
            login: Notify::new(),
            other_account: AtomicBool::new(false),
            stall: matches!(end, EndWait::Timeout),
        });
        let mut builder = durable_artifact_test_builder(workspace, Arc::clone(&inner));
        builder.model = parked.clone();
        if parked.stall {
            builder.config = builder
                .config
                .with_model_operation_timeout(Duration::from_millis(500));
        }
        let sessions = DurableSessionRuntime::current(
            Arc::new(TestCreateStore::default()),
            RuntimeDurability::Required,
        )?;
        let agent = sessions.create("create:parked-root", builder).await?;
        let mut turn = agent
            .start(CommandId::new("start:parked-root")?, "wait for login")
            .await?
            .into_turn()
            .ok_or("new turn")?;
        if parked.stall {
            let result = tokio::time::timeout(Duration::from_secs(10), turn.result()).await??;
            assert!(parked.prepared.load(Ordering::Acquire));
            assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
            assert_eq!(inner.calls.load(Ordering::Acquire), 0);
            agent.shutdown().await?;
            continue;
        }
        let turn_id = turn.turn_id;
        let mut events = turn.take_events()?;
        // A liveness bound only: generous, so load never trips it.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if matches!(
                    events.recv().await?.kind(),
                    AgentEventKind::ModelCredentialWait { waiting: true }
                ) {
                    return Ok::<_, crate::TurnEventError>(());
                }
            }
        })
        .await??;
        assert_eq!(
            agent.credential_wait(),
            Some(crate::runtime::CredentialWait::Turn(turn_id))
        );
        match end {
            EndWait::Cancel => {
                turn.control().cancel().await?;
            }
            EndWait::Shutdown => {
                let _ = agent.shutdown().await;
            }
            EndWait::DifferentAccount | EndWait::Timeout => parked.login.notify_one(),
        }
        let result = tokio::time::timeout(Duration::from_secs(30), turn.result()).await??;
        match end {
            EndWait::Cancel | EndWait::Shutdown => assert!(
                matches!(result.outcome(), TurnResultOutcome::Cancelled(_)),
                "{end:?}: {:?}",
                result.outcome()
            ),
            EndWait::DifferentAccount | EndWait::Timeout => assert!(
                matches!(result.outcome(), TurnResultOutcome::Failed(_)),
                "{end:?}: {:?}",
                result.outcome()
            ),
        }
        assert_eq!(inner.calls.load(Ordering::Acquire), 0, "{end:?} dispatched");
        assert!(agent.credential_wait().is_none(), "{end:?}");
        let _ = agent.shutdown().await;
    }
    Ok(())
}

struct WaitingCompaction {
    inner: Arc<RecoveryCompactionModel>,
    ready: AtomicBool,
    release: Notify,
    park_after_prepare: bool,
    prepared: AtomicBool,
}

impl LanguageModel for WaitingCompaction {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move {
            if !self.ready.load(Ordering::Acquire) {
                return Err(RuntimeModelAuthorityError::AwaitingCredential);
            }
            Arc::clone(&self.inner)
                .revalidate_runtime_authority(checked_at)
                .await
        })
    }

    fn wait_for_runtime_authority(
        self: Arc<Self>,
    ) -> plakous_model::RuntimeModelAuthorityWaitOperation {
        Box::pin(async move {
            self.release.notified().await;
            self.ready.store(true, Ordering::Release);
            Ok(())
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let summary = plan.request().input().items().iter().any(|item| item.blocks().iter().any(|block|
            matches!(block, ContentBlock::Text(text) if text.text() == plakous_model::SEMANTIC_COMPACTION_INSTRUCTION)));
        let prepared = Arc::clone(&self.inner).prepare_call(plan, context)?;
        if summary && self.park_after_prepare && !self.prepared.swap(true, Ordering::AcqRel) {
            self.ready.store(false, Ordering::Release);
        }
        Ok(prepared)
    }
}

#[tokio::test]
async fn idle_compaction_credential_wait_resumes_or_observes_operator_interrupt() -> TestResult {
    for (interrupt, after_prepare) in [(false, false), (true, false), (false, true)] {
        idle_compaction_wait_case(interrupt, after_prepare).await?;
    }
    Ok(())
}

async fn idle_compaction_wait_case(interrupt: bool, after_prepare: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let (agent, source) = seeded_compaction_source(
        &sessions,
        Arc::clone(&workspace),
        "create:workflow-login-wait",
        93_000,
    )
    .await?;
    let (mut builder, model) =
        recovery_compaction_fixture(Arc::clone(&workspace), CompactionFixtureOutcome::Summary)?;
    let waiting = Arc::new(WaitingCompaction {
        inner: Arc::clone(&model),
        ready: AtomicBool::new(after_prepare),
        release: Notify::new(),
        park_after_prepare: after_prepare,
        prepared: AtomicBool::new(false),
    });
    builder.model = waiting.clone();
    let interrupted = Arc::new(AtomicBool::new(false));
    let probe = Arc::clone(&interrupted);
    agent.set_storage_interrupt(Arc::new(move || probe.load(Ordering::Acquire)));
    let endpoint = agent.session_endpoint();
    let compact = tokio::spawn(async move {
        endpoint
            .compact_session(AgentCompactSessionRequest::new(
                "compact:workflow-login-wait".to_owned(),
                source.session_id,
                source.branch_id,
                source.checkpoint_id,
                AgentCompactionReason::Manual,
                builder,
            ))
            .await
    });
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while agent.credential_wait() != Some(crate::runtime::CredentialWait::SessionWorkflow) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(model.starts.load(Ordering::Acquire), 0);
    assert_eq!(waiting.prepared.load(Ordering::Acquire), after_prepare);
    let (other_builder, _) =
        recovery_compaction_fixture(workspace, CompactionFixtureOutcome::Summary)?;
    let second = tokio::time::timeout(
        Duration::from_secs(1),
        agent
            .session_endpoint()
            .compact_session(AgentCompactSessionRequest::new(
                "compact:second-while-parked".to_owned(),
                source.session_id,
                source.branch_id,
                source.checkpoint_id,
                AgentCompactionReason::Manual,
                other_builder,
            )),
    )
    .await?;
    assert!(
        matches!(second, Err(AgentSessionEndpointError::Busy)),
        "{second:?}"
    );
    assert!(
        agent
            .prompt("do not admit a root during parked compaction")
            .await
            .is_err()
    );
    if interrupt {
        interrupted.store(true, Ordering::Release);
    } else {
        waiting.release.notify_one();
    }
    let result = tokio::time::timeout(Duration::from_secs(30), compact).await??;
    assert!(agent.credential_wait().is_none());
    if interrupt {
        assert!(!matches!(
            result,
            Ok(AgentCompactSessionOutcome::Compacted { .. })
        ));
        assert_eq!(model.starts.load(Ordering::Acquire), 0);
    } else {
        assert!(
            matches!(result, Ok(AgentCompactSessionOutcome::Compacted { .. })),
            "{result:?}"
        );
        assert_eq!(model.starts.load(Ordering::Acquire), 1);
    }
    agent.shutdown().await?;
    Ok(())
}
