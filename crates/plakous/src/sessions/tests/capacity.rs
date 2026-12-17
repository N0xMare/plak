//! Store admission reserve: ordinary work stops before the headroom that
//! settlement, terminal publication and recovery need.

use super::*;
use plakous_agent::internal::StoreAdmission;
use plakous_agent::{AgentErrorKind, CommandId, ControlError, ControlErrorKind, TurnCommand};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

const ROOMY_CHECKPOINTS: usize = 4096;

fn checkpoint_options(checkpoints: usize) -> TestResult<MemoryStoreLimits> {
    let nonzero = |value| NonZeroUsize::new(value).ok_or("nonzero SQLite fixture limit");
    Ok(MemoryStoreLimits::new(
        nonzero(64)?,
        nonzero(64)?,
        nonzero(checkpoints)?,
        nonzero(1 << 20)?,
        nonzero(256 << 20)?,
        nonzero(16)?,
    ))
}

fn open_store(path: &Path, checkpoints: usize) -> TestResult<(Arc<SqliteRowStore>, AgentSessions)> {
    let store = Arc::new(SqliteRowStore::open(
        path,
        checkpoint_options(checkpoints)?,
    )?);
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    Ok((store, sessions))
}

async fn close_store(store: Arc<SqliteRowStore>, sessions: AgentSessions) -> TestResult {
    drop(sessions);
    store.shutdown().await?;
    Ok(())
}

/// Smallest checkpoint limit at which `admission` stops exactly at `used`.
fn limit_stopping_at(admission: StoreAdmission, used: u64) -> TestResult<usize> {
    let limit = (used..=used.saturating_mul(2).saturating_add(16))
        .find(|limit| admission.threshold(*limit) == used)
        .ok_or("no checkpoint limit stops at the requested usage")?;
    Ok(usize::try_from(limit)?)
}

fn binding(
    workspace: &Arc<WorkspacePolicy>,
    account: &[u8],
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<Mutex<Option<PreparedCallRecord>>>,
)> {
    completing_runtime_binding_with_capture_and_durability(
        Arc::clone(workspace),
        descriptor()?,
        account,
        LocalDurabilityDisposition::DurableRequired,
    )
}
const FILLER_TURNS: usize = 4;

/// Runs turns in filler sessions until the feed holds `target` publications.
async fn fill_to(
    sessions: &AgentSessions,
    store: &SqliteRowStore,
    workspace: &Arc<WorkspacePolicy>,
    target: u64,
) -> TestResult<Vec<SessionLocator>> {
    let mut fillers = Vec::new();
    while store.usage().await?.bounds()[0].used() < target {
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                SessionOperationId::new(format!("capacity:filler-{}", fillers.len()))?,
                binding(workspace, b"capacity-filler")?.0,
            ))
            .await?;
        for _ in 0..FILLER_TURNS {
            if store.usage().await?.bounds()[0].used() >= target {
                break;
            }
            let result = session.agent().prompt("fill").await?.result().await?;
            assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
        }
        fillers.push(session.release().await?);
    }
    Ok(fillers)
}

async fn start_rejection(session: &OpenedSession, command: &str) -> TestResult<ControlError> {
    let submission = session
        .agent()
        .command(TurnCommand::Start {
            command_id: CommandId::new(command)?,
            input: "begin more work".to_owned().into(),
        })
        .await;
    Ok(match submission {
        Ok(submission) => submission
            .acknowledgement()
            .rejection()
            .cloned()
            .ok_or("a root was admitted without ordinary headroom")?,
        Err(error) => error,
    })
}

#[tokio::test]
async fn sqlite_ordinary_pressure_refuses_roots_until_deletion() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("pressure.sqlite3");
    let (store, sessions) = open_store(&database, ROOMY_CHECKPOINTS)?;
    let fillers = fill_to(&sessions, &store, &workspace, 160).await?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("capacity:main")?,
            binding(&workspace, b"capacity-main")?.0,
        ))
        .await?;
    let main = session.release().await?;
    let used = store.usage().await?.bounds()[0].used();
    close_store(store, sessions).await?;

    // Verify the pressure preflight even on a store already over its configured threshold.
    let ordinary_stop = used - 1;
    let limit = limit_stopping_at(StoreAdmission::Ordinary, ordinary_stop)?;
    let (store, sessions) = open_store(&database, limit)?;
    let (runtime, prepared) = binding(&workspace, b"capacity-main")?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("capacity:open-main")?,
            main,
            runtime,
        ))
        .await?
    else {
        return Err("main session did not reopen quiescently".into());
    };
    assert_eq!(
        store.usage().await?.bounds()[0].used(),
        used,
        "open wrote state"
    );

    // (a) No ordinary headroom: the next root is refused before admission,
    // typed, and writes nothing.
    let refused = start_rejection(&session, "capacity:refused-root").await?;
    assert_eq!(refused.kind(), ControlErrorKind::StoragePressure);
    assert!(
        refused
            .message()
            .contains(&format!("(ordinary writes stop at {ordinary_stop})")),
        "{}",
        refused.message()
    );
    let prompt_error = session
        .agent()
        .prompt("still refused")
        .await
        .expect_err("prompt was admitted without ordinary headroom");
    assert_eq!(prompt_error.kind(), AgentErrorKind::Session);
    assert_eq!(store.usage().await?.bounds()[0].used(), used);
    assert!(test_lock(&prepared).is_none());
    let main = session.release().await?;
    assert!(sessions.head_is_quiescent(main).await?);
    assert!(store.usage().await?.bounds()[0].ordinary_exhausted());

    // Deletion is never refused for capacity, and it is the remedy.
    for filler in fillers {
        let archived = sessions.archive(filler).await?;
        sessions
            .delete(archived.session_id(), archived.archived_revision())
            .await?;
    }
    assert!(store.usage().await?.bounds()[0].used() < ordinary_stop);
    let (runtime, prepared) = binding(&workspace, b"capacity-main")?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("capacity:open-after-delete")?,
            main,
            runtime,
        ))
        .await?
    else {
        return Err("main session did not reopen after deletion".into());
    };
    let result = session
        .agent()
        .prompt("continue after deletion")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert!(test_lock(&prepared).is_some());
    session.release().await?;
    close_store(store, sessions).await
}

/// Recovery of a saved provider decision is settlement, not ordinary work.
/// Reopen the interrupted file at its ordinary limit and prove it closes once.
#[tokio::test]
async fn recovery_closes_into_the_reserve_without_another_provider_call() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("recovery-reserve.sqlite3");
    let (working, used) = {
        let store = Arc::new(SqliteRowStore::open(
            &database,
            MemoryStoreLimits::default(),
        )?);
        let probe = Probe::new(store.clone(), Cut::Settled);
        let sessions = sessions_over(&probe, RuntimeDurability::Required)?;
        let (runtime, prepared) = binding(&workspace, b"reserve")?;
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                SessionOperationId::new("reserve:create")?,
                runtime,
            ))
            .await?;
        let (working, _) = interrupt_prompt(session, &probe).await?;
        assert!(test_lock(&prepared).is_some());
        (working, store.usage().await?.bounds()[0].used())
    };
    let limit = limit_stopping_at(StoreAdmission::Ordinary, used)?;
    let (store, sessions) = open_store(&database, limit)?;
    assert!(store.usage().await?.ordinary_exhausted().is_some());
    let mut head = working;
    for attempt in 0..2 {
        let (runtime, prepared) = binding(&workspace, b"reserve")?;
        let OpenSessionOutcome::Opened { session, .. } = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!("reserve:open:{attempt}"))?,
                head,
                runtime,
            ))
            .await?
        else {
            return Err("settled attempt failed to close at the admission limit".into());
        };
        assert!(test_lock(&prepared).is_none());
        assert!(session.agent().abandoned_turn().is_none());
        let closed = session.release().await?;
        assert_ne!(working, closed);
        if attempt == 1 {
            assert_eq!(head, closed);
        }
        assert!(sessions.head_is_quiescent(closed).await?);
        assert_eq!(store.usage().await?.bounds()[0].used(), used + 1);
        head = closed;
    }
    close_store(store, sessions).await
}

fn counting_compaction_binding(
    workspace: &Arc<WorkspacePolicy>,
    account: &[u8],
    starts: &Arc<AtomicUsize>,
) -> TestResult<SessionRuntimeBinding> {
    let descriptor = descriptor()?;
    let authority = scripted_authority(&descriptor, account)?;
    let scripted = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_content_sensitive_observation()
            .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
    );
    let model: Arc<dyn LanguageModel> = {
        let starts = Arc::clone(starts);
        Arc::new(scripted.with_preparer(move |scripted, plan, context| {
            let starts = Arc::clone(&starts);
            Ok(
                prepare_completion(scripted, plan, context)?.map_start(move |start| {
                    starts.fetch_add(1, Ordering::AcqRel);
                    start
                }),
            )
        }))
    };
    let configured = crate::test_model::configured_compaction_model(
        model,
        descriptor,
        authority,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let builder = AgentBuilder::new(
        configured,
        ToolRegistryBuilder::default().freeze(),
        Arc::clone(workspace),
    )
    .request_policy(AgentRequestPolicy::new(
        GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
        ReasoningPolicy::default(),
    ))
    .identity_sources(
        Arc::new(FixedClock::new(timestamp()?)),
        Arc::new(SystemIdGenerator),
    );
    Ok(SessionRuntimeBinding::new(builder))
}

/// A source session with two compactable turns, retained behind filler so
/// the reserve of the limit chosen next is several commits wide.
struct CompactionFixture {
    _directory: TempDir,
    workspace: Arc<WorkspacePolicy>,
    database: PathBuf,
    source: SessionLocator,
    used: u64,
}

async fn compaction_fixture() -> TestResult<CompactionFixture> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("compaction-pressure.sqlite3");
    let (store, sessions) = open_store(&database, ROOMY_CHECKPOINTS)?;
    fill_to(&sessions, &store, &workspace, 64).await?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("capacity:compact-source")?,
            binding(&workspace, b"capacity-compact")?.0,
        ))
        .await?;
    for input in ["older intent", "latest protected intent"] {
        let result = session.agent().prompt(input).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let source = session.release().await?;
    let used = store.usage().await?.bounds()[0].used();
    close_store(store, sessions).await?;
    Ok(CompactionFixture {
        _directory: directory,
        workspace,
        database,
        source,
        used,
    })
}

/// Compacts the fixture's source under a checkpoint limit whose ordinary
/// threshold is `ordinary_stop`, returning both attempts of one operation.
async fn compact_under_pressure(
    fixture: &CompactionFixture,
    ordinary_stop: u64,
    cut: Cut,
) -> TestResult<(
    CompactSessionOutcome,
    CompactSessionOutcome,
    usize,
    u64,
    u64,
)> {
    let limit = limit_stopping_at(StoreAdmission::Ordinary, ordinary_stop)?;
    let store = Arc::new(SqliteRowStore::open(
        &fixture.database,
        checkpoint_options(limit)?,
    )?);
    let sessions = sessions_over(&Probe::new(store.clone(), cut), RuntimeDurability::Required)?;
    // Compaction runs through the open session's driver.
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("capacity:open-compact-source")?,
            fixture.source,
            binding(&fixture.workspace, b"capacity-compact")?.0,
        ))
        .await?
    else {
        return Err("compaction source did not reopen quiescently".into());
    };
    assert_eq!(
        store.usage().await?.bounds()[0].used(),
        fixture.used,
        "open wrote state"
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let compact = || -> TestResult<CompactSessionRequest> {
        Ok(CompactSessionRequest::new(
            SessionOperationId::new("capacity:compact")?,
            fixture.source,
            CompactReason::Manual,
            counting_compaction_binding(&fixture.workspace, b"capacity-compact", &starts)?,
        ))
    };
    let first = sessions.compact(compact()?).await?;
    let settled = store.usage().await?.bounds()[0].used();
    let repeated = sessions.compact(compact()?).await?;
    assert_eq!(
        store.usage().await?.bounds()[0].used(),
        settled,
        "a repeated compaction wrote state"
    );
    let _ = session.release().await;
    close_store(store, sessions).await?;
    Ok((
        first,
        repeated,
        starts.load(Ordering::Acquire),
        settled,
        StoreAdmission::Settlement.threshold(u64::try_from(limit)?),
    ))
}

/// The paid compaction's prepare and its prepared recovery locator (the
/// first fence out of `Prepared`) are the last ordinary commits that fit; the
/// dispatch after the locator and the completion land in the settlement
/// reserve, so it publishes once and a retry never dispatches again.
#[tokio::test]
async fn sqlite_paid_compaction_completion_settles_past_the_ordinary_threshold() -> TestResult {
    let fixture = compaction_fixture().await?;
    let ordinary_stop = fixture.used + 2;
    let (first, repeated, starts, settled, settlement_stop) =
        compact_under_pressure(&fixture, ordinary_stop, Cut::Observe).await?;
    let CompactSessionOutcome::Compacted { target, .. } = first else {
        return Err(format!("paid compaction did not publish under settlement: {first:?}").into());
    };
    assert_ne!(target, fixture.source);
    assert!(matches!(
        repeated,
        CompactSessionOutcome::Compacted { target: repeated, .. } if repeated == target
    ));
    assert_eq!(starts, 1, "compaction dispatched other than once");
    assert!(
        settled > ordinary_stop && settled <= settlement_stop,
        "used={} settled={settled} stop={ordinary_stop}",
        fixture.used
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_refused_compaction_fence_fails_without_recovery_or_dispatch() -> TestResult {
    let fixture = compaction_fixture().await?;
    let ordinary_stop = fixture.used + 1;
    let (first, repeated, starts, settled, settlement_stop) =
        compact_under_pressure(&fixture, ordinary_stop, Cut::RefuseFence).await?;
    assert!(
        matches!(first, CompactSessionOutcome::Failed { .. }),
        "{first:?}"
    );
    assert!(
        matches!(repeated, CompactSessionOutcome::Failed { .. }),
        "{repeated:?}"
    );
    assert_eq!(starts, 0, "a refused fence reached the provider");
    assert!(settled > ordinary_stop && settled <= settlement_stop);
    Ok(())
}

/// A deletion interrupted after its archive leaves the session archived and
/// its state retained. Archiving again cannot reach it, but
/// `delete_archived` finds the archived head and reclaims it; once the
/// tombstone exists the session counts as gone.
#[tokio::test]
async fn sqlite_an_archive_left_by_an_interrupted_delete_is_reclaimed_on_rerun() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("interrupted-delete.sqlite3");
    let (store, sessions) = open_store(&database, ROOMY_CHECKPOINTS)?;
    let locator = *fill_to(&sessions, &store, &workspace, 12)
        .await?
        .last()
        .ok_or("no filler session")?;
    let retained = store.usage().await?;
    sessions.archive(locator).await?;

    let again = sessions
        .archive(locator)
        .await
        .expect_err("an archived session was archived again");
    assert_eq!(again.kind(), AgentSessionsErrorKind::NotFound);
    assert_eq!(
        store.usage().await?.bounds()[0].used(),
        retained.bounds()[0].used()
    );
    let report = sessions
        .delete_archived(locator.session_id())
        .await?
        .ok_or("the archived session was not found")?;
    assert!(report.reclaimed_checkpoints() > 0);
    let reclaimed = store.usage().await?;
    assert!(reclaimed.bounds()[0].used() < retained.bounds()[0].used());
    assert!(
        sessions
            .delete_archived(locator.session_id())
            .await?
            .is_none()
    );
    close_store(store, sessions).await
}
