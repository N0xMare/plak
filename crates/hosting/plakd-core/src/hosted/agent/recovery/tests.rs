//! Recovery over real child sessions: a real runtime database, a real
//! unknown-outcome turn, the process hub, and the product's own reopen
//! (`ParentSessionPort` over `reopen_spawned_child`). The child binding is the
//! offline fixture shaped like a product coding session, so the product's
//! projection gate admits its reopen.

use crate::hosted::runtime::test_kit::BlockOn as _;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Duration;

use plakous::agent::{CommandId, TurnResultOutcome};
use plakous::model::ModelErrorKind;
use plakous::sessions::{OpenSessionOutcome, OpenSessionRequest, OpenedSession, SessionLocator};
use plakous_offline_crash_harness::protocol::CrashBoundary;
use plakous_offline_crash_harness::{
    BoundaryController, projected_terminal_failure_runtime_binding,
};
use serde_json::json;

use super::*;

mod face;
mod followup_recompile;
mod live_lease;
mod parent_followup;
mod saturated_retask;
mod spawn_accounts;
mod successor;
use crate::hosted::agent::{ApiTopologyParent, NATIVE_RUN_MAX_MODEL_ROUNDS, ProductStateRoots};
use crate::hosted::agent_tree::{
    CustodyClaim, MemoryTreeStore, PersistedTree, ProductAgentTree, Revision, TURN_ABANDONED,
    TreeCustody, TreeStore, TreeStoreError,
};
use crate::hosted::binding::{CompositionSelection, ResolvedProtocol};
use crate::orchestration::protocol::{
    AdoptCandidateRequest, AttemptStatus, MessagePurpose, NodeStatus, SendAgentMessageRequest,
    SpawnAgentRequest, Tier, WriterMode,
};

/// A tree store whose publishes can be refused on demand.
#[derive(Default)]
struct SwitchableStore {
    inner: MemoryTreeStore,
    refuse: AtomicBool,
    refuse_sealed: AtomicBool,
    refuse_seal_failed: AtomicBool,
    capacity_full: AtomicBool,
    capacity_waiting: AtomicBool,
}

impl TreeStore for SwitchableStore {
    fn storage_unavailable(&self) -> bool {
        self.capacity_waiting.load(Ordering::Acquire)
    }
    fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.inner.exists(tree_id)
    }

    fn ids(&self) -> Result<Vec<String>, TreeStoreError> {
        self.inner.ids()
    }

    fn save(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
    ) -> Result<Revision, TreeStoreError> {
        if self.capacity_full.load(Ordering::Acquire) {
            self.capacity_waiting.store(true, Ordering::Release);
            return Err(TreeStoreError::storage_full());
        }
        if self.refuse.load(Ordering::SeqCst)
            || (self.refuse_sealed.load(Ordering::SeqCst) && !tree.candidates().is_empty())
            || (self.refuse_seal_failed.load(Ordering::SeqCst)
                && tree.attempts().values().any(|attempt| {
                    attempt
                        .failure
                        .as_ref()
                        .is_some_and(|failure| failure.kind == "seal_failed")
                }))
        {
            return Err(TreeStoreError::unavailable("injected tree store refusal"));
        }
        self.inner.save(tree, claim)
    }

    fn load(&self, tree_id: &str) -> Result<Option<PersistedTree>, TreeStoreError> {
        self.inner.load(tree_id)
    }

    fn custody_port(&self) -> &dyn TreeCustody {
        self.inner.custody_port()
    }
}

#[tokio::test]
async fn child_retirement_capacity_pause_keeps_attempt_pending_until_operator_cancel() {
    let fixture = Fixture::new("child-retirement-capacity-cancel");
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created child session")
    };
    let locator = session.release().await.unwrap();
    mutate_and_publish(&fixture.runtime, &id, {
        let (id, locator) = (id.clone(), locator);
        move |tree| tree.record_child_session(&id, &locator.to_string())
    })
    .await
    .unwrap();
    let prior = fixture
        .runtime
        .read(|tree| tree.attempt(&id).unwrap().clone())
        .unwrap();
    fixture.store.capacity_full.store(true, Ordering::Release);
    let runtime = fixture.runtime.clone();
    let child = id.clone();
    let task = tokio::spawn(async move {
        runtime
            .record_then_apply(&child, {
                let child = child.clone();
                move |tree| tree.record_host_cancellation(&child)
            })
            .await
    });
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !fixture.store.storage_unavailable() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !task.is_finished(),
        "a capacity pause has no terminal or retirement completion"
    );
    fixture
        .runtime
        .read(|tree| {
            let attempt = tree.attempt(&id).unwrap();
            assert_eq!(attempt.attempt_id, prior.attempt_id);
            assert_eq!(attempt.status, prior.status);
            assert_eq!(attempt.failure, prior.failure);
        })
        .unwrap();
    let _ = fixture.runtime.cancel_live(&id).await;
    assert!(task.await.unwrap().is_err());
    fixture
        .runtime
        .read(|tree| {
            assert!(
                !tree
                    .fault_reason(&id)
                    .is_some_and(|reason| reason.contains("tree publish refused"))
            );
            assert_eq!(tree.attempt(&id).unwrap().attempt_id, prior.attempt_id);
        })
        .unwrap();
    fixture.store.capacity_full.store(false, Ordering::Release);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

pub(crate) struct Fixture {
    root: tempfile::TempDir,
    tree_id: String,
    runtime: Arc<ProductTopologyRuntime>,
    parent: SpawnParent,
    evidence: PathBuf,
    store: Arc<SwitchableStore>,
    vcs: Arc<crate::hosted::occupancy_vcs::fake::FakeVcs>,
    failure_kind: ModelErrorKind,
    binding: crate::hosted::runtime::test_kit::SwitchableChildRuntime,
}

#[tokio::test]
async fn a_closed_runtime_refuses_recovery_ownership() {
    let fixture = Fixture::new("closed-recovery-not-held");
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    assert!(matches!(
        claim_child(&fixture.runtime, "root").await,
        Err(ChildOwner::Closed)
    ));
}

#[tokio::test]
async fn sql_deleted_cascade_views_rebuild_through_real_reopen_in_postorder() {
    use crate::hosted::agent_tree::{AgentCommand, AgentCommandKind};
    use crate::orchestration::protocol::AttemptScopedRequest;
    use crate::orchestration::store::SqliteTreeStore;

    async fn terminal(fixture: &Fixture, id: &str) -> TreeFeed {
        let command = format!("deleted:{id}");
        fixture
            .runtime
            .mutate_then_emit(false, {
                let (command, id) = (command.clone(), id.to_owned());
                move |tree| {
                    tree.record_command(AgentCommand::intent(
                        &command,
                        &id,
                        tree.attempt(&id).map(|attempt| attempt.attempt_id.clone()),
                        AgentCommandKind::Start,
                        "fail".to_owned(),
                        Vec::new(),
                    ))
                    .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        let sessions = fixture.sessions();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                spawn_child_operation_id(&fixture.tree_id, id).unwrap(),
                fixture.binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("created session required")
        };
        let binding = session.locator();
        fixture
            .runtime
            .mutate_then_emit_borrowed_for_test(false, |tree| {
                tree.record_child_session(id, &binding.to_string())
                    .map_err(|error| error.message)
            })
            .await
            .unwrap();
        session
            .agent()
            .start(CommandId::new(command).unwrap(), "fail")
            .await
            .unwrap()
            .result()
            .unwrap()
            .clone()
            .result()
            .await
            .unwrap();
        let locator = session.release().await.unwrap();
        read_tree_feed(&sessions, locator.session_id(), 0)
            .await
            .unwrap()
    }

    let fixture =
        Fixture::with_failure_kind("deleted-cascade-reopen", ModelErrorKind::InvalidRequest);
    let (parent, child, sessionless) = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            let mut snapshot = tree.current_epoch().clone();
            snapshot.max_depth = 2;
            snapshot.digest = snapshot.compute_digest();
            tree.install_snapshot(snapshot);
            let parent = tree
                .spawn_agent("root", &SpawnAgentRequest::test_orchestrate(), None)
                .unwrap()
                .agent_id;
            let child = tree
                .spawn_agent(&parent, &SpawnAgentRequest::test_review(), None)
                .unwrap()
                .agent_id;
            let sessionless = tree
                .spawn_agent(&parent, &SpawnAgentRequest::test_review(), None)
                .unwrap()
                .agent_id;
            tree.close_agent(
                &parent,
                &AttemptScopedRequest {
                    agent_id: sessionless.clone(),
                    expected_attempt_id: None,
                },
                None,
            )
            .unwrap();
            Ok((parent, child, sessionless))
        })
        .await
        .unwrap();
    let child_feed = terminal(&fixture, &child).await;
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (child, child_feed) = (child.clone(), child_feed.clone());
            move |tree| {
                child_feed
                    .apply(tree, &child)
                    .map(|_| ())
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let parent_feed = terminal(&fixture, &parent).await;
    let mut live = fixture.runtime.read(ProductAgentTree::clone).unwrap();
    parent_feed.apply(&mut live, &parent).unwrap();
    assert!(
        ProductAgentTree::reopen(live.to_persisted())
            .session_recovery_targets()
            .is_empty(),
        "ordinary reopen must not select stopped or fresh sessionless nodes"
    );
    let database = fixture.root.path().join("tree.sqlite3");
    let store = Arc::new(SqliteTreeStore::open(&database).unwrap());
    fixture
        .runtime
        .read(|tree| {
            let mut unpublished = tree.clone();
            unpublished.acknowledge_revision(Revision::published(0));
            let _ = store.save_in_custody(&unpublished).unwrap();
        })
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    rusqlite::Connection::open(&database).unwrap().execute_batch(
        "UPDATE agent_nodes SET fold_order=NULL;
         UPDATE agent_nodes SET status='running',active_turn=0 WHERE parent_agent_id IS NOT NULL;
         DELETE FROM node_session_heads WHERE child_id IS NOT NULL;
         UPDATE agent_attempts SET status='running',candidate_id=NULL,turn_id=NULL,ended_at=NULL,
             blocked_kind=NULL,blocked_account=NULL,blocked_resets_at=NULL,failure_kind=NULL,failure_message=NULL,
             turns=0,tool_calls=0,input_tokens=0,output_tokens=0,submit_harness_nudge=0;
         UPDATE agent_commands SET fact=NULL,turn_id=NULL,accepted_seq=NULL;
         DELETE FROM agent_feed_cursors;",
    ).unwrap();
    let deleted = store.load(&fixture.tree_id).unwrap().unwrap();
    assert!(
        deleted
            .rows()
            .operations()
            .contains_key(&format!("child_session:{child}"))
    );
    assert!(
        deleted
            .rows()
            .operations()
            .contains_key(&format!("child_session:{parent}"))
    );
    let runtime = crate::hosted::topology_runtime::insert_root_with(
        fixture.tree_id.clone(),
        ProductAgentTree::reopen(deleted),
        store.clone(),
        None,
    )
    .await
    .unwrap();
    runtime.remember_rejoin_spec(Arc::new(fixture.parent.clone()));
    let targets = runtime
        .read(ProductAgentTree::session_recovery_targets)
        .unwrap();
    assert!(
        targets.iter().position(|id| id == &parent).unwrap()
            > targets.iter().position(|id| id == &child).unwrap()
    );
    assert!(targets.contains(&sessionless));
    // This is the product's real reopen recovery entry, not explicit fold calls.
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert_eq!(report.recovered.len(), 3);
    assert_eq!(
        runtime
            .read(ProductAgentTree::session_recovery_targets)
            .unwrap(),
        [] as [String; 0]
    );
    // Exact opens add release/head records. Advance the no-deletion oracle to
    // the same authoritative tails before comparing its derived rows.
    for id in [&child, &parent] {
        let locator = runtime
            .read(|tree| tree.node(id).unwrap().session_locator.clone().unwrap())
            .unwrap();
        let locator: SessionLocator = locator.parse().unwrap();
        let feed = read_tree_feed(
            &fixture.sessions(),
            locator.session_id(),
            live.feed_cursor(&locator.session_id().to_string()),
        )
        .await
        .unwrap();
        feed.apply(&mut live, id).unwrap();
    }
    runtime
        .read(|rebuilt| {
            for id in [&child, &parent, &sessionless] {
                assert_eq!(rebuilt.node(id).unwrap(), live.node(id).unwrap());
                assert_eq!(rebuilt.attempt(id).unwrap(), live.attempt(id).unwrap());
            }
            assert_eq!(rebuilt.messages(), live.messages());
            assert_eq!(rebuilt.operations(), live.operations());
            assert_eq!(rebuilt.commands(), live.commands());
        })
        .unwrap();
    let again = recover_tree(&fixture.tree_id).await.unwrap();
    assert!(again.recovered.is_empty() && again.refused.is_empty());
    assert!(
        fixture
            .sessions()
            .accepted_create(&spawn_child_operation_id(&fixture.tree_id, &sessionless).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn acknowledged_queued_effect_settles_once_when_feed_is_refused() {
    use crate::hosted::occupancy_vcs::fake::FakeOp;
    let fixture = Fixture::new("refused-feed-queued-effect");
    let child = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &SpawnAgentRequest::test_named("implement", Tier::Mutate, "implement", "work")
                    .with_fork(),
                None,
            )
            .map(|spawned| spawned.agent_id)
            .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let driver = fixture.runtime.driver();
    {
        let mut tree = driver.tree_handle_for_test().lock().unwrap();
        tree.record_host_cancellation(&child).unwrap();
        driver.save(&mut tree).unwrap();
        driver
            .fold_and_commit(&mut tree, |tree| tree.fold_due(&child))
            .unwrap();
        assert!(tree.owes_effects());
        assert_eq!(tree.revision, tree.stored_revision);
    }
    let feed = TreeFeed {
        session_id: fixture.tree_id.clone(),
        retained_from: 1,
        below_retained: None,
        heads: Vec::new(),
        head_turns: std::collections::BTreeMap::default(),
        records: Vec::new(),
        reads: crate::hosted::agent_tree::TreeFeedReads::default(),
    };
    assert_eq!(fixture.vcs.calls_of(FakeOp::Seal).len(), 0);
    assert!(
        super::super::feed_projection::apply_on_driver(
            driver,
            Arc::new(feed.clone()),
            "missing-agent"
        )
        .await
        .is_err()
    );
    assert_eq!(
        fixture.vcs.calls_of(FakeOp::Seal).len(),
        1,
        "a refused feed must not drop earlier acknowledged tickets"
    );
    assert!(
        super::super::feed_projection::apply_on_driver(
            driver,
            Arc::new(feed.clone()),
            "missing-agent"
        )
        .await
        .is_err()
    );
    assert_eq!(fixture.vcs.calls_of(FakeOp::Seal).len(), 1);
    assert!(!driver.read(ProductAgentTree::owes_effects).unwrap());
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn stale_incremental_feed_retries_once_from_start_without_losing_wait_evidence() {
    use super::super::feed_projection::{apply_on_runtime, retry_tree_feed};
    use crate::hosted::agent_tree::{AgentCommand, AgentCommandKind, TreeProjectorError};
    let fixture =
        Fixture::with_failure_kind("stale-incremental-feed", ModelErrorKind::InvalidRequest);
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created session required")
    };
    fixture
        .runtime
        .mutate_then_emit_borrowed_for_test(false, |tree| {
            tree.record_child_session(&id, &session.locator().to_string())
                .unwrap();
            tree.record_command(AgentCommand::intent(
                "stale-feed-start",
                &id,
                tree.attempt(&id).map(|attempt| attempt.attempt_id.clone()),
                AgentCommandKind::Start,
                "fail",
                Vec::new(),
            ))
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    session
        .agent()
        .start(CommandId::new("stale-feed-start").unwrap(), "fail")
        .await
        .unwrap()
        .result()
        .unwrap()
        .clone()
        .result()
        .await
        .unwrap();
    let locator = session.release().await.unwrap();
    let full = read_tree_feed(&sessions, locator.session_id(), 0)
        .await
        .unwrap();
    fixture
        .runtime
        .mutate_then_emit_borrowed_for_test(false, |tree| {
            tree.project_feed(&id, &full.session_id, &full.records[..1], &full.reads)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await
        .unwrap();
    let mut stale = read_tree_feed(&sessions, locator.session_id(), 1)
        .await
        .unwrap();
    stale
        .reads
        .insert_waits(locator, vec![("carried-wait".to_owned(), true)]);
    let mut expected_reads = full.reads.clone();
    expected_reads.extend_waits_from(&stale.reads);
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.clear_feed_views();
            Ok(())
        })
        .await
        .unwrap();
    let mut calls = 0;
    let (projection, _) = retry_tree_feed(&sessions, stale.clone(), |feed| {
        calls += 1;
        if calls == 2 {
            assert_eq!(feed.records.first().unwrap().header().seq.get(), 1);
            assert_eq!(feed.reads, expected_reads);
        }
        apply_on_runtime(&fixture.runtime, feed, &id)
    })
    .await
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(
        projection.cursor,
        full.records.last().unwrap().header().seq.get()
    );
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.attempt(&id).unwrap().usage.turns, 1);
            assert!(tree.node(&id).unwrap().fold_order.is_some());
        })
        .unwrap();
    let mut calls = 0;
    let refused = retry_tree_feed(&sessions, stale, |_| {
        calls += 1;
        std::future::ready(Err::<(), _>(TreeProjectorError::RefoldRequired))
    })
    .await
    .unwrap_err();
    assert_eq!(calls, 2, "a second refusal never spins");
    assert_eq!(refused.code, TopologyErrorCode::OperationRecoveryRequired);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn explicit_deleted_fold_rebuilds_in_the_existing_recovery_pass() {
    use crate::hosted::agent_tree::{AgentCommand, AgentCommandKind};
    let fixture = Fixture::with_failure_kind("live-deleted-fold", ModelErrorKind::InvalidRequest);
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created session required")
    };
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (id, locator) = (id.clone(), session.locator().to_string());
            move |tree| {
                tree.record_child_session(&id, &locator).unwrap();
                tree.record_command(AgentCommand::intent(
                    "live-rebuild-start",
                    &id,
                    tree.attempt(&id).map(|attempt| attempt.attempt_id.clone()),
                    AgentCommandKind::Start,
                    "fail",
                    Vec::new(),
                ))
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    session
        .agent()
        .start(CommandId::new("live-rebuild-start").unwrap(), "fail")
        .await
        .unwrap()
        .result()
        .unwrap()
        .clone()
        .result()
        .await
        .unwrap();
    let locator = session.release().await.unwrap();
    let feed = read_tree_feed(&sessions, locator.session_id(), 0)
        .await
        .unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (feed, id) = (feed.clone(), id.clone());
            move |tree| {
                feed.apply(tree, &id)
                    .map(|_| ())
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let mut expected = fixture.runtime.read(ProductAgentTree::clone).unwrap();
    fixture
        .runtime
        .mutate_then_emit_borrowed_for_test(false, |tree| {
            tree.clear_feed_views();
            Ok(())
        })
        .await
        .unwrap();
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert!(report.recovered.contains(&id));
    let final_feed = read_tree_feed(
        &sessions,
        locator.session_id(),
        expected.feed_cursor(&locator.session_id().to_string()),
    )
    .await
    .unwrap();
    final_feed.apply(&mut expected, &id).unwrap();
    fixture
        .runtime
        .read(|rebuilt| {
            assert_eq!(rebuilt.node(&id).unwrap(), expected.node(&id).unwrap());
            assert_eq!(
                rebuilt.attempt(&id).unwrap(),
                expected.attempt(&id).unwrap()
            );
            assert_eq!(rebuilt.messages(), expected.messages());
            assert_eq!(rebuilt.operations(), expected.operations());
            assert_eq!(rebuilt.commands(), expected.commands());
        })
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn interactive_exit_batches_real_root_and_child_leases_without_settling() {
    use plakous_offline_crash_harness::script::ScriptPlan;
    use plakous_offline_crash_harness::scripted_runtime_binding;

    let fixture = Fixture::new("exit-live-leases");
    let sessions = fixture.sessions();
    let root = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("exit-root").unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap();
    let CreateSessionOutcome::Created { session: root, .. } = root else {
        panic!("created root required")
    };
    let root_agent = root.agent().clone();
    let locator = root.locator();
    let mut actors = vec![root_agent];
    let mut results = Vec::new();
    let mut gates = Vec::new();
    for _ in 0..2 {
        let gate = plakous_offline_crash_harness::gate::GateHandle::new();
        let script = Arc::new(
            serde_json::from_value::<ScriptPlan>(json!({
                "version": 1,
                "stall_ignores_cancellation": true,
                "model_cleanup_timeout_ms": 50,
                "steps": [{"stream": [{"gate": gate.script()}], "output": {"text": "late actor result"}}]
            }))
            .unwrap(),
        );
        let id = fixture.spawn();
        let evidence = fixture.root.path().join(format!("{id}.evidence.jsonl"));
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &evidence).unwrap();
        let binding =
            scripted_runtime_binding(fixture.root.path(), controller, Arc::clone(&script)).unwrap();
        let created = sessions
            .create(CreateSessionRequest::new(
                spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
                binding,
            ))
            .await
            .unwrap();
        let CreateSessionOutcome::Created { session, .. } = created else {
            panic!("created child required")
        };
        let agent = session.agent().clone();
        let submission = agent
            .start(CommandId::new(format!("live:{id}")).unwrap(), "stall")
            .await
            .unwrap();
        let result = submission.result().unwrap().clone();
        let turn = result.turn_id();
        let child_locator = session.locator();
        fixture.bind_turn(&id, &child_locator, turn);
        let control = agent.turn_control(turn).unwrap();
        assert!(
            fixture
                .runtime
                .try_occupy_live(
                    id,
                    Box::new(crate::hosted::agent::live::ChildActorHandle::new(
                        &crate::hosted::TaskSet::new(),
                        AttachedCodingSession {
                            output_bound_rederived: None,
                            reachability_probe: None,
                            sessions: Arc::clone(&sessions),
                            opened: Some(session),
                            recovered_turn: None,
                            locator: child_locator,
                            topology_owner: None,
                        },
                        turn,
                        control
                    ))
                )
                .await
                .is_ok()
        );
        // A liveness bound only: generous, so load never trips it.
        tokio::time::timeout(Duration::from_secs(30), gate.entered())
            .await
            .unwrap();
        actors.push(agent);
        results.push(result);
        gates.push(gate);
    }
    for result in &results {
        assert!(
            tokio::time::timeout(Duration::ZERO, result.clone().result())
                .await
                .is_err(),
            "each dispatched child must still be held at its gate"
        );
    }
    // Abort recovery before any child grant can be reacquired.
    assert!(
        fixture
            .runtime
            .track_recovery(crate::hosted::TaskSet::new().spawn(std::future::pending()))
    );
    let root = AttachedCodingSession {
        output_bound_rederived: None,
        reachability_probe: None,
        sessions: Arc::clone(&sessions),
        opened: Some(root),
        recovered_turn: None,
        locator,
        topology_owner: Some(fixture.tree_id.clone()),
    };
    let db = rusqlite::Connection::open(fixture.database()).unwrap();
    let mutations = || {
        db.query_row::<i64, _, _>("SELECT semantic_mutations FROM store_meta", [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    let active = || {
        db.query_row::<i64, _, _>(
            "SELECT count(*) FROM branches WHERE active_owner IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(active(), 3);
    let before = mutations();
    let started = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(1),
        root.abandon_and_release(Duration::from_millis(400)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(fixture.runtime.is_closed());
    assert!(!fixture.runtime.recovery_running());
    assert_eq!(active(), 0);
    assert_eq!(
        mutations(),
        before + 1,
        "one transaction for root and both children"
    );
    for agent in &actors {
        assert!(
            agent
                .start(CommandId::new("after-exit").unwrap(), "not admitted")
                .await
                .is_err()
        );
    }
    for gate in gates {
        gate.release();
    }
    for result in results {
        let _ = tokio::time::timeout(Duration::from_secs(30), result.result())
            .await
            .unwrap();
    }
    assert_eq!(
        mutations(),
        before + 1,
        "late actors cannot publish after release"
    );
}

struct LateReleaseChild {
    sessions: Arc<AgentSessions>,
    session: OpenedSession,
    turn: plakous::model::TurnId,
    entered: Arc<tokio::sync::Notify>,
    finish: Arc<tokio::sync::Notify>,
}

impl crate::hosted::topology_runtime::LiveChildHandle for LateReleaseChild {
    fn agent(&self) -> Option<plakous::agent::Agent> {
        Some(self.session.agent().clone())
    }
    fn turn_id(&self) -> plakous::model::TurnId {
        self.turn
    }
    fn turn_control(&self) -> plakous::agent::TurnControl {
        panic!("unused fixture control")
    }
    fn follow_up(
        &self,
        _: CommandId,
        _: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Err("unused".into()) })
    }

    fn follow_up_barrier(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        None
    }
    fn restart(
        &mut self,
        _: crate::hosted::agent_tree_tools::TreeDriver,
        _: CommandId,
        _: String,
        _delivery: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    ) -> Pin<Box<dyn Future<Output = Result<plakous::agent::TurnResultHandle, String>> + Send + '_>>
    {
        Box::pin(async { Err("unused".into()) })
    }
    fn release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
    ) -> Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.finish.notified().await;
            match self.session.release().await {
                Ok(locator) => {
                    let (cursor, recorded) =
                        super::super::live::release_observation(&driver, locator);
                    super::super::live::released_with_feed(
                        &self.sessions,
                        locator,
                        None,
                        cursor,
                        recorded,
                    )
                    .await
                }
                Err(error) => crate::hosted::topology_runtime::LiveRelease {
                    feed: None,
                    locator: error.released_locator().map(|locator| locator.to_string()),
                    failure: Some(error.to_string()),
                },
            }
        })
    }
    fn cancel_and_release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        dispatched: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>> {
        if let Some(dispatched) = dispatched {
            let _ = dispatched.send(());
        }
        self.release(driver)
    }
}

#[tokio::test]
async fn panicking_child_create_frees_startup_owner_and_triggers_recovery() {
    use crate::hosted::agent_tree_tools::{SpawnBindError, SpawnStart};

    let fixture = Fixture::new("startup-create-panic");
    let start = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.pin_bind_hints_for_test(crate::hosted::orchestration::BindHints::from_names(
                &["claude"],
                &[],
            ));
            let binding = crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model");
            tree.pin_template("review", binding);
            let spawned = tree
                .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map_err(|error| error.message)?;
            let node = tree.node(&spawned.agent_id).unwrap();
            Ok(SpawnStart {
                description: node.description.clone(),
                prompt: node.prompt.clone(),
                output_schema_json: node.output_schema_json.clone(),
                turn_token: tree.attempt(&spawned.agent_id).unwrap().turn_token,
                path: node.path.display().to_string(),
                tier: node.tier,
                // A frozen reference: this fixture's tree has no root line
                // head record to resolve a kind through.
                account: "claude/frozen".to_owned(),
                tuple_id: node.tuple_id.clone(),
                effort: node.effort.clone(),
                spawned,
            })
        })
        .await
        .unwrap();
    let id = start.spawned.agent_id.clone();
    let panic_binding = fixture.binding.install(Arc::new(|_, _, _| {
        panic!("injected create panic payload must not be persisted")
    }));
    let recovered = Arc::new(tokio::sync::Notify::new());
    let notified = recovered.clone();
    fixture
        .runtime
        .set_retirement_recovery(Arc::new(move || notified.notify_one()))
        .await;
    let binder = crate::hosted::agent::children::ProductChildSessionBinder {
        parent: fixture.parent.clone(),
    };
    let result = binder.bind(start).await;
    assert!(
        matches!(result, Err(SpawnBindError::RecoveryRequired { .. })),
        "{result:?}"
    );
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), recovered.notified())
        .await
        .expect("panic cleanup must trigger recovery");
    assert!(!fixture.runtime.live.lock().await.contains_key(&id));
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::RecoveryRequired);
            assert_eq!(
                tree.attempt(&id).unwrap().failure.as_ref().unwrap().message,
                "child startup owner ended without finishing"
            );
        })
        .unwrap();
    drop(panic_binding);
    let port = ParentSessionPort {
        parent: fixture.parent.clone(),
    };
    match recover_child(&fixture.runtime, &port, &id, None).await {
        Ok(receipt) => assert!(receipt.recovered),
        Err(error) => assert_ne!(error.code, TopologyErrorCode::RecoveryOwnerLive),
    }
}

#[tokio::test]
async fn late_release_allows_in_process_recover_agent_without_held_lease() {
    late_release_recovery(false, false).await;
}

#[tokio::test]
async fn submitted_late_release_settles_completed_in_background() {
    late_release_recovery(true, false).await;
}

#[tokio::test]
async fn installed_retirement_recovery_starts_a_pass_after_late_release() {
    late_release_recovery(true, true).await;
}

async fn late_release_recovery(submitted: bool, installed: bool) {
    let fixture = Fixture::new("late-real-release");
    let id = fixture.spawn();
    let CreateSessionOutcome::Created { session, .. } = fixture
        .sessions()
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("expected created");
    };
    let turn = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    fixture.bind_turn(&id, &session.locator(), turn);
    let (reports, mut report_rx) = tokio::sync::watch::channel(None);
    if submitted {
        fixture
            .runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    let token = tree.attempt(&id).unwrap().turn_token;
                    tree.submit_result(
                        &id,
                        &crate::orchestration::protocol::SubmitResultRequest {
                            turn_token: token,
                            output_json: r#"{"ok":true}"#.into(),
                        },
                        None,
                    )
                    .unwrap();
                    Ok(())
                }
            })
            .await
            .unwrap();
        if installed {
            install_retirement_recovery(&fixture.runtime, &fixture.tree_id).await;
        } else {
            let tree_id = fixture.tree_id.clone();
            fixture
                .runtime
                .set_retirement_recovery(Arc::new(move || {
                    let reports = reports.clone();
                    start_tree_recovery(tree_id.clone(), move |report| {
                        reports.send_replace(report);
                    });
                }))
                .await;
        }
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        fixture
            .runtime
            .try_occupy_live(
                id.clone(),
                Box::new(LateReleaseChild {
                    sessions: fixture.sessions(),
                    session,
                    turn,
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let runtime = fixture.runtime.clone();
    let child = id.clone();
    let caller = tokio::spawn(async move { runtime.cancel_live(&child).await });
    entered.notified().await;
    tokio::time::pause();
    tokio::time::advance(
        plakous_host_protocol::limits::HOST_CANCEL_SETTLE_TIMEOUT
            + plakous_host_protocol::limits::HOST_SESSION_RELEASE_TIMEOUT
            + Duration::from_secs(1),
    )
    .await;
    assert!(caller.await.unwrap().is_err());
    let port = ParentSessionPort {
        parent: fixture.parent.clone(),
    };
    assert_eq!(
        recover_child(&fixture.runtime, &port, &id, None)
            .await
            .unwrap_err()
            .code,
        TopologyErrorCode::RecoveryOwnerLive
    );
    tokio::time::resume();
    if installed {
        // Every run started so far found the child's owner live.
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.runtime.recovery_running() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let runtime = fixture.runtime.clone();
    let child = id.clone();
    let joined = tokio::spawn(async move { runtime.cancel_live(&child).await });
    finish.notify_one();
    joined.await.unwrap().unwrap();
    if installed {
        // Only a run the installed callback starts after the late release
        // can settle the child now.
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture
                .runtime
                .read(|tree| tree.attempt(&id).unwrap().status)
                .unwrap()
                != AttemptStatus::Completed
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    if submitted {
        if !installed {
            loop {
                if report_rx
                    .borrow_and_update()
                    .as_ref()
                    .is_some_and(|report| report.recovered.contains(&id))
                {
                    break;
                }
                report_rx.changed().await.unwrap();
            }
        }
        fixture
            .runtime
            .read(|tree| {
                assert_eq!(tree.attempt(&id).unwrap().status, AttemptStatus::Completed);
                assert_eq!(
                    tree.attempt(&id).unwrap().output_json.as_deref(),
                    Some(r#"{"ok":true}"#)
                );
            })
            .unwrap();
        return;
    }
    let receipt = recover_child(&fixture.runtime, &port, &id, None)
        .await
        .unwrap();
    assert!(receipt.recovered);
    assert_eq!(receipt.attempt, Some(AttemptStatus::Running));
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
}

#[tokio::test]
async fn abandonment_during_late_release_retains_real_agent_capability() {
    let fixture = Fixture::new("late-abandon-agent");
    let id = fixture.spawn();
    let CreateSessionOutcome::Created { session, .. } = fixture
        .sessions()
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("expected created");
    };
    let agent = session.agent().clone();
    let turn = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        fixture
            .runtime
            .try_occupy_live(
                id.clone(),
                Box::new(LateReleaseChild {
                    sessions: fixture.sessions(),
                    session,
                    turn,
                    entered: entered.clone(),
                    finish,
                })
            )
            .await
            .is_ok()
    );
    let runtime = fixture.runtime.clone();
    let caller = tokio::spawn(async move { runtime.cancel_live(&id).await });
    entered.notified().await;
    tokio::time::pause();
    tokio::time::advance(
        plakous_host_protocol::limits::HOST_CANCEL_SETTLE_TIMEOUT
            + plakous_host_protocol::limits::HOST_SESSION_RELEASE_TIMEOUT
            + Duration::from_secs(1),
    )
    .await;
    assert!(caller.await.unwrap().is_err());
    let agents = crate::hosted::topology_runtime::abandon_live_agents(&fixture.tree_id).await;
    assert!(agents.iter().any(|owned| owned.id() == agent.id()));
    tokio::time::resume();
    plakous::sessions::abandon_and_release(&agents, Duration::from_millis(200))
        .await
        .unwrap();
}

impl Fixture {
    pub(crate) fn new(tree_id: &str) -> Self {
        Self::with_failure_kind(tree_id, ModelErrorKind::OutcomeUnknown)
    }

    fn with_failure_kind(tree_id: &str, failure_kind: ModelErrorKind) -> Self {
        Self::with_runner(tree_id, failure_kind, None)
    }

    fn with_runner(tree_id: &str, failure_kind: ModelErrorKind, runner_id: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let evidence = root.path().join("evidence.jsonl");
        let workspace = root.path().to_path_buf();
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &evidence).unwrap();
        let state_roots =
            ProductStateRoots::with_doubles(root.path().join("plak"), root.path().join("state"));
        let binding = crate::hosted::runtime::test_kit::SwitchableChildRuntime::new(Arc::new(
            move |_, _, _| {
                projected_terminal_failure_runtime_binding(
                    &workspace,
                    controller.clone(),
                    failure_kind,
                )
                .map_err(|error| error.to_string())
            },
        ));
        let state_roots = binding.with_roots(state_roots);
        let vcs = Arc::new(crate::hosted::occupancy_vcs::fake::FakeVcs::new());
        let mut tree = ProductAgentTree::bootstrap_root_for_test_with(
            vcs.clone(),
            tree_id,
            "root",
            "owner",
            root.path().to_path_buf(),
            "selected-tuple",
            WriterMode::SingleLease,
        )
        .unwrap();
        if let Some(runner_id) = runner_id {
            tree.place_genesis_root(crate::orchestration::tree::NodePlacement {
                runner_id: Some(runner_id.into()),
                workspace: Some(crate::orchestration::tree::NodeWorkspace {
                    root: root.path().to_path_buf(),
                    cwd: root.path().to_path_buf(),
                }),
            })
            .unwrap();
        }
        let store = Arc::new(SwitchableStore::default());
        let runtime = crate::hosted::topology_runtime::insert_root_with(
            tree_id,
            tree,
            Arc::clone(&store) as Arc<dyn TreeStore>,
            None,
        )
        .block()
        .unwrap();
        let parent = SpawnParent::Api(ApiTopologyParent {
            root_profile: None,
            created_output_bound: None,
            prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
            product_home: None,
            tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
            workspace_root: root.path().to_path_buf(),
            cwd: root.path().to_path_buf(),
            plan_state_authority: tree_id.into(),
            composition: CompositionSelection::Direct,
            topology_tree_id: Some(tree_id.into()),
            topology_caller_id: None,
            state_roots,
            model: "vendor/parent".into(),
            effort: None,
            target: crate::hosted::binding::ApiTarget::OpenRouter {
                wire: ResolvedProtocol::Chat,
                account: "openrouter".parse().unwrap(),
            },
            scheduled_compaction: true,
            max_model_rounds: NATIVE_RUN_MAX_MODEL_ROUNDS,
            topology_enabled: true,
            continue_after_loss: false,
        });
        std::fs::create_dir_all(root.path().join("plak")).unwrap();
        runtime.remember_rejoin_spec(Arc::new(parent.clone()));
        Self {
            root,
            tree_id: tree_id.to_owned(),
            runtime,
            parent,
            evidence,
            store,
            vcs,
            failure_kind,
            binding,
        }
    }

    fn database(&self) -> PathBuf {
        self.root.path().join("plak").join("runtime.sqlite3")
    }

    fn sessions(&self) -> Arc<AgentSessions> {
        self.parent.state_roots().runtime_sessions().unwrap()
    }

    fn spawn(&self) -> String {
        self.runtime
            .mutate_then_emit(false, |tree| {
                tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                    .map(|spawned| spawned.agent_id)
                    .map_err(|error| error.message)
            })
            .block()
            .unwrap()
    }

    async fn stuck_fork(&self) -> String {
        let id = self
            .runtime
            .mutate_then_emit(false, |tree| {
                tree.spawn_agent(
                    "root",
                    &SpawnAgentRequest::test_named("implement", Tier::Mutate, "implement", "work")
                        .with_fork(),
                    None,
                )
                .map(|spawned| spawned.agent_id)
                .map_err(|error| error.message)
            })
            .await
            .unwrap();
        let sessions = self.sessions();
        let (session, handle, _) = self.start_failing_turn(&sessions, &id).await;
        Self::await_unknown_outcome(&handle).await;
        self.bind_turn(&id, &session.locator(), handle.turn_id());
        session.release().await.unwrap();
        self.runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    tree.record_host_retirement(&id, "lost owner".into())
                        .and_then(|value| tree.fold_due(&id).map(|_| value))
                        .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        id
    }

    fn binding(&self) -> SessionRuntimeBinding {
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &self.evidence)
                .unwrap();
        projected_terminal_failure_runtime_binding(self.root.path(), controller, self.failure_kind)
            .unwrap()
    }

    /// Creates `id`'s session under the spawn's own create identity and
    /// starts the turn that ends with an unknown outcome.
    async fn start_failing_turn(
        &self,
        sessions: &Arc<AgentSessions>,
        id: &str,
    ) -> (
        OpenedSession,
        plakous::agent::TurnResultHandle,
        plakous::agent::TurnControl,
    ) {
        let release = self.root.path().join(format!("release-{id}"));
        let controller = BoundaryController::quiet_gated_from_evidence_path(
            CrashBoundary::ProviderDispatchOne,
            &self.evidence,
            &release,
        )
        .unwrap();
        let binding = projected_terminal_failure_runtime_binding(
            self.root.path(),
            controller,
            ModelErrorKind::OutcomeUnknown,
        )
        .unwrap();
        let operation_id = spawn_child_operation_id(&self.tree_id, id).unwrap();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(operation_id, binding))
            .await
            .unwrap()
        else {
            panic!("created session required")
        };
        let submission = session
            .agent()
            .start(
                CommandId::new(format!("stuck:{id}")).unwrap(),
                "fail with an unknown outcome",
            )
            .await
            .unwrap();
        let handle = submission.result().unwrap().clone();
        // Capture the active capability before the fast unknown-outcome
        // fixture can retire it; callers retain it through waiter cleanup.
        let control = session.agent().turn_control(handle.turn_id()).unwrap();
        std::fs::write(release, "release").unwrap();
        (session, handle, control)
    }

    async fn quiescent_after_reopen(&self, locator: SessionLocator) -> SessionLocator {
        let OpenSessionOutcome::Opened { session, .. } = self
            .sessions()
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!(
                    "quiet:{}:{}",
                    self.tree_id,
                    locator.checkpoint_id()
                ))
                .unwrap(),
                locator,
                self.binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("local reopen must abandon the old uncertainty");
        };
        session.release().await.unwrap()
    }

    async fn await_unknown_outcome(handle: &plakous::agent::TurnResultHandle) {
        let terminal = handle.clone().result().await.unwrap();
        assert!(
            matches!(terminal.outcome(), TurnResultOutcome::RecoveryRequired(_)),
            "{:?}",
            terminal.outcome()
        );
    }

    fn bind_turn(&self, id: &str, locator: &SessionLocator, turn: plakous::model::TurnId) {
        self.runtime
            .mutate_then_emit_borrowed_for_test(false, |tree| {
                tree.bind_session_locator(id, locator.to_string())
                    .map_err(|error| error.message)?;
                tree.bind_attempt_turn(id, turn.to_string())
                    .map_err(|error| error.message)?;
                tree.set_active_turn(id, true)
                    .map_err(|error| error.message)
            })
            .block()
            .unwrap();
    }

    /// The stranding failure mode: a child's turn ends with an unknown
    /// outcome, its live owner is the turn waiter, and the session store
    /// refuses the waiter's own recycle reopen, so the turn is never
    /// abandoned and the node is left `recovery_required`.
    pub(crate) async fn stuck_child(&self) -> String {
        let id = self.spawn();
        let sessions = self.sessions();
        let (session, handle, control) = self.start_failing_turn(&sessions, &id).await;
        let turn = handle.turn_id();
        Self::await_unknown_outcome(&handle).await;
        let locator = session.locator();
        self.bind_turn(&id, &locator, turn);
        let live = crate::hosted::agent::live::ChildActorHandle::new(
            &self.runtime.driver().release_owners(),
            AttachedCodingSession {
                output_bound_rederived: None,
                reachability_probe: None,
                sessions,
                opened: Some(session),
                recovered_turn: None,
                locator,
                topology_owner: None,
            },
            turn,
            control,
        );
        let watcher = live.watcher();
        assert!(
            self.runtime
                .try_occupy_live(id.clone(), Box::new(live))
                .await
                .is_ok()
        );
        refuse_checkpoints(&self.database());
        watcher.watch(
            crate::hosted::agent::children::TurnWaiterRegistration::register(
                self.runtime.driver(),
                &id,
            )
            .await
            .unwrap(),
            Arc::clone(&self.runtime.live),
            None,
            None,
            handle,
        );
        assert!(
            self.has_turn_waiter(&id),
            "the waiter registers before its watch starts"
        );
        tokio::time::timeout(Duration::from_secs(60), async {
            // The waiter's registration ends with its task.
            while self.runtime.live.lock().await.contains_key(&id)
                || self.status(&id) != NodeStatus::RecoveryRequired
                || self.has_turn_waiter(&id)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the waiter did not settle: {:?} {:?}",
                self.status(&id),
                self.failure_kind(&id)
            )
        });
        assert_eq!(
            self.failure_kind(&id).as_deref(),
            Some("turn_recovery_required")
        );
        admit_checkpoints(&self.database());
        id
    }

    fn has_turn_waiter(&self, id: &str) -> bool {
        self.runtime.read(|tree| tree.has_turn_waiter(id)).unwrap()
    }

    pub(crate) fn status(&self, id: &str) -> NodeStatus {
        self.runtime
            .read(|tree| tree.node(id).unwrap().presentation_status(tree.state))
            .unwrap()
    }

    fn attempt_status(&self, id: &str) -> AttemptStatus {
        self.runtime
            .read(|tree| tree.attempt(id).unwrap().status)
            .unwrap()
    }

    pub(crate) fn failure_kind(&self, id: &str) -> Option<String> {
        self.runtime
            .read(|tree| {
                tree.attempt(id)
                    .and_then(|attempt| attempt.failure.as_ref())
                    .map(|failure| failure.kind.clone())
            })
            .unwrap()
    }

    fn locator(&self, id: &str) -> Option<String> {
        self.runtime
            .read(|tree| tree.node(id).unwrap().session_locator.clone())
            .unwrap()
    }

    fn snapshot(
        &self,
        id: &str,
    ) -> (
        u64,
        crate::hosted::agent_tree::NodeRecord,
        Option<AttemptStatus>,
    ) {
        self.runtime
            .read(|tree| {
                (
                    tree.revision,
                    tree.node(id).unwrap().clone(),
                    tree.attempt(id).map(|attempt| attempt.status),
                )
            })
            .unwrap()
    }

    fn dispatches(&self) -> usize {
        std::fs::read_to_string(&self.evidence)
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"]
                    == "provider_dispatched"
            })
            .count()
    }

    fn live_nodes(&self) -> usize {
        self.runtime
            .read(|tree| {
                tree.nodes()
                    .values()
                    .filter(|node| node.status != NodeStatus::Closed)
                    .count()
            })
            .unwrap()
    }

    /// A topology tool through the product's own ports, exactly as the idle
    /// `invoke_tool` and a model's call reach it.
    async fn invoke(&self, name: &str, arguments: serde_json::Value) -> (bool, serde_json::Value) {
        let receipt = crate::hosted::agent::invoke_topology_tool_on_hub(
            &self.tree_id,
            None,
            name,
            &arguments,
            &format!("{name}:{}", recovery_operation_kind()),
        )
        .await
        .unwrap();
        (
            receipt.succeeded,
            serde_json::from_str(&receipt.detail)
                .unwrap_or(serde_json::Value::String(receipt.detail)),
        )
    }

    async fn recover_agent(&self, id: &str) -> (bool, serde_json::Value) {
        self.invoke("recover_agent", json!({ "agent_id": id }))
            .await
    }
}

fn code(refusal: &serde_json::Value) -> &str {
    refusal["code"].as_str().unwrap_or_default()
}

fn refuse_checkpoints(database: &Path) {
    rusqlite::Connection::open(database)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_recovery BEFORE INSERT ON checkpoints BEGIN \
             SELECT RAISE(FAIL, 'injected checkpoint refusal'); END;",
        )
        .unwrap();
}

/// Makes the branch's last released lease active again, as if a holder in
/// another process still had it. It expires on its original clock.
fn reinstate_released_lease(database: &Path) {
    let changed = rusqlite::Connection::open(database)
        .unwrap()
        .execute(
            "UPDATE branches SET active_owner=released_owner,active_fence=released_fence,\
             active_time=released_time,active_ns=released_ns,\
             active_duration=released_duration,released_owner=NULL,released_fence=NULL,\
             released_time=NULL,released_ns=NULL,released_duration=NULL \
             WHERE released_owner IS NOT NULL",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1, "one released lease to reinstate");
}

fn release_reinstated_lease(database: &Path) {
    let changed = rusqlite::Connection::open(database)
        .unwrap()
        .execute(
            "UPDATE branches SET released_owner=active_owner,released_fence=active_fence,\
             released_time=active_time,released_ns=active_ns,\
             released_duration=active_duration,active_owner=NULL,active_fence=NULL,\
             active_time=NULL,active_ns=NULL,active_duration=NULL,previous_time=NULL,\
             previous_ns=NULL WHERE active_owner IS NOT NULL",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1, "one reinstated lease to release");
}

fn admit_checkpoints(database: &Path) {
    rusqlite::Connection::open(database)
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_recovery;")
        .unwrap();
}

#[tokio::test]
async fn quiescent_failed_child_terminal_before_tree_publication_delivers_withheld_result_once() {
    let fixture = Fixture::with_failure_kind(
        "child-terminal-before-tree-publication",
        ModelErrorKind::Protocol,
    );
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("new child session required")
    };
    let source = session.locator();
    let submission = session
        .agent()
        .start(
            CommandId::new("child-crash-terminal").unwrap(),
            "synthetic work",
        )
        .await
        .unwrap();
    let handle = submission.into_result().unwrap();
    fixture.bind_turn(&id, &source, handle.turn_id());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.submit_result(
                    &id,
                    &crate::orchestration::protocol::SubmitResultRequest {
                        turn_token: 1,
                        output_json: r#"{"ok":true}"#.into(),
                    },
                    None,
                )
                .map_err(|error| error.message)?;
                assert!(
                    tree.pending_result_mail("root").is_empty(),
                    "result remains withheld before terminal publication"
                );
                Ok(())
            }
        })
        .await
        .unwrap();
    let terminal = handle.result().await.unwrap();
    assert!(matches!(terminal.outcome(), TurnResultOutcome::Failed(_)));
    let head = session.release().await.unwrap();
    assert!(sessions.head_is_quiescent(head).await.unwrap());
    assert_ne!(head, source);
    let dispatches = fixture.dispatches();
    // Crash cut: only runtime terminal authority is committed. The tree still
    // binds its pre-turn source and has not published completion or result mail.
    let reopened = ProductAgentTree::reopen(fixture.store.load(&fixture.tree_id).unwrap().unwrap());
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            *tree = reopened;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::Running);
    assert!(
        fixture
            .runtime
            .read(|tree| tree.recovery_owed(&id))
            .unwrap()
    );
    crate::hosted::agent::recover_owed_children(&fixture.parent, &fixture.runtime).await;
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Failed);
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("turn_failed"));
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.attempt(&id).unwrap().output_json.clone())
            .unwrap()
            .as_deref(),
        Some(r#"{"ok":true}"#)
    );
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.pending_result_mail("root").len())
            .unwrap(),
        1
    );
    let message = fixture
        .runtime
        .read(|tree| tree.pending_result_mail("root")[0].message_id.clone())
        .unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let message = message.clone();
            move |tree| {
                tree.acknowledge_mail(&message)
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let (ok, repeated) = fixture.recover_agent(&id).await;
    assert!(ok, "{repeated}");
    assert_eq!(repeated["recovered"], false);
    assert!(
        fixture
            .runtime
            .read(|tree| tree.pending_result_mail("root").is_empty())
            .unwrap()
    );
    assert_eq!(
        fixture.dispatches(),
        dispatches,
        "reopen must never redispatch"
    );
}

/// A child stranded by a refused recycle is settled by `recover_agent`
/// through the product reopen: a refusal while the store still refuses says
/// why with its exact code and settles nothing; the retry interrupts the
/// child with its attempt open (law L) without replaying the model; and
/// close frees the node's slot.
#[tokio::test]
async fn recover_agent_settles_a_stranded_child_through_the_product_reopen() {
    let fixture = Fixture::new("recover-tool");
    let id = fixture.stuck_child().await;
    let dispatched = fixture.dispatches();

    refuse_checkpoints(&fixture.database());
    let (succeeded, refused) = fixture.recover_agent(&id).await;
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "recovery_storage_unavailable", "{refused}");
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    assert_eq!(
        fixture.failure_kind(&id).as_deref(),
        Some("turn_recovery_required")
    );
    admit_checkpoints(&fixture.database());

    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], true);
    assert!(receipt["failure_kind"].is_null(), "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Running);
    assert_eq!(fixture.dispatches(), dispatched, "nothing was replayed");

    // The first settlement wins: a repeat reopens nothing and changes nothing.
    let revision = fixture.runtime.read(|tree| tree.revision).unwrap();
    let (succeeded, repeat) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{repeat}");
    assert_eq!(repeat["recovered"], false);
    assert_eq!(
        fixture.runtime.read(|tree| tree.revision).unwrap(),
        revision
    );

    let before = fixture.live_nodes();
    let (succeeded, closed) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(succeeded, "{closed}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.live_nodes() + 1, before, "close freed the slot");
}

/// The same stranded child is settled by the background pass a tree open
/// runs, through the same product reopen, and the pass reports it.
#[tokio::test]
async fn the_recovery_pass_settles_a_stranded_child_through_the_product_reopen() {
    let fixture = Fixture::new("recover-pass");
    let quiet: Vec<String> = (0..2).map(|_| fixture.spawn()).collect();
    let id = fixture.stuck_child().await;
    let dispatched = fixture.dispatches();
    let before: Vec<_> = quiet
        .iter()
        .map(|quiet| (fixture.status(quiet), fixture.attempt_status(quiet)))
        .collect();

    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert_eq!(report.recovered, vec![id.clone()]);
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    let note = report.note().unwrap();
    assert!(note.contains(&id) && note.contains("close_agent"), "{note}");
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Running);
    assert_eq!(fixture.failure_kind(&id), None);
    assert_eq!(fixture.dispatches(), dispatched, "nothing was replayed");
    let after: Vec<_> = quiet
        .iter()
        .map(|quiet| (fixture.status(quiet), fixture.attempt_status(quiet)))
        .collect();
    assert_eq!(before, after, "only the stranded child changed");

    let again = recover_tree(&fixture.tree_id).await.unwrap();
    assert!(again.note().is_none(), "a second pass has nothing to do");
    assert!(recover_tree("recover-no-such-tree").await.is_none());
}

#[tokio::test]
async fn recovering_a_stuck_fork_keeps_its_attempt_and_seals_nothing() {
    let fixture = Fixture::new("recover-seal-receipt");
    let id = fixture.stuck_fork().await;
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["status"], "interrupted");
    assert_eq!(receipt["attempt"], "running");
    assert!(receipt["failure_kind"].is_null(), "{receipt}");
    assert!(receipt.get("workspace_recovery").is_none(), "{receipt}");
    assert!(
        fixture
            .runtime
            .read(|tree| tree.attempt(&id).unwrap().candidate_id.is_none())
            .unwrap()
    );
    assert!(
        fixture
            .vcs
            .calls_of(crate::hosted::occupancy_vcs::fake::FakeOp::Seal)
            .is_empty()
    );
}

#[tokio::test]
async fn a_recovery_run_reports_a_stuck_fork_recovered_without_ambiguity() {
    let fixture = Fixture::new("recover-seal-pass");
    let id = fixture.stuck_fork().await;
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert_eq!(report.recovered, vec![id.clone()]);
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert!(!report.note().unwrap().contains("recovery_vcs_ambiguous"));
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
}

/// The reopen that abandons a turn moves the head, so a retry's reopen
/// finds it quiescent. With no in-process memory of the abandonment, the
/// retry reads the abandonment from the child's feed (spec 03 section 14.2)
/// and interrupts the child, attempt open.
#[tokio::test]
async fn a_retry_after_a_refused_settlement_derives_the_abandonment_from_the_feed() {
    let fixture = Fixture::new("recover-retry-from-feed");
    let id = fixture.stuck_fork().await;
    fixture.store.refuse.store(true, Ordering::SeqCst);
    let (succeeded, refused) = fixture.recover_agent(&id).await;
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "recovery_storage_unavailable");
    fixture.store.refuse.store(false, Ordering::SeqCst);
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], true, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    assert_eq!(fixture.failure_kind(&id), None);
    let stored = ProductAgentTree::reopen(fixture.store.load(&fixture.tree_id).unwrap().unwrap());
    assert_eq!(stored.node(&id).unwrap().status, NodeStatus::Interrupted);
}

/// A lease another owner still holds is `recovery_lease_held`, exactly:
/// `recover_agent` waits out only its own short wait, and the background
/// pass never waits. Once the holder lets go, the retry settles the attempt.
#[tokio::test]
async fn a_held_lease_is_refused_as_recovery_lease_held() {
    let fixture = Fixture::new("recover-lease");
    let id = fixture.spawn();
    // The holder is an attachment this process still has open: the store's
    // dead-holder probe cannot reclaim it, so the lease stays held.
    let holder = fixture.sessions();
    let (held, handle, _) = fixture.start_failing_turn(&holder, &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    fixture.bind_turn(&id, &held.locator(), handle.turn_id());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "child turn outcome is unknown".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let before = fixture.snapshot(&id);

    // The background pass makes exactly the try `recover_agent` repeats,
    // without waiting; its duration is one try's cost on this host now.
    let pass_started = std::time::Instant::now();
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    let one_try = pass_started.elapsed();
    assert_eq!(report.recovered, [] as [String; 0]);
    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].0, id);
    assert_eq!(
        report.refused[0].1.code,
        TopologyErrorCode::RecoveryLeaseHeld
    );
    assert!(report.note().unwrap().contains("recovery_lease_held"));

    // The lease wait outlasts several tries however loaded the host is, so
    // there is a poll between tries for the probe to observe.
    let lease_wait = Duration::from_millis(1500).max(one_try * 3);
    test_lease_wait::set(lease_wait);
    let started = std::time::Instant::now();
    // Between polls of the held lease the child is not held, so a recycle
    // or another recovery of it is not queued behind the wait. The probe is
    // budgeted by the lease wait, not by wall time: it must see the child
    // held and then free again before `recover_agent` returns.
    let recover = fixture.recover_agent(&id);
    tokio::pin!(recover);
    let mut seen_held = false;
    let mut freed_while_waiting = false;
    let (succeeded, refused) = loop {
        tokio::select! {
            biased;
            outcome = &mut recover => break outcome,
            () = tokio::time::sleep(Duration::from_millis(5)) => {
                if fixture.runtime.is_recovering(&id) {
                    seen_held = true;
                } else {
                    freed_while_waiting |= seen_held;
                }
            }
        }
    };
    assert!(
        freed_while_waiting,
        "recover_agent held the child while polling"
    );
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "recovery_lease_held", "{refused}");
    assert!(started.elapsed() >= lease_wait, "it waited");
    assert!(started.elapsed() < lease_wait + Duration::from_secs(20));
    assert_eq!(fixture.snapshot(&id).1.status, before.1.status);
    assert_eq!(
        fixture.failure_kind(&id).as_deref(),
        Some("turn_recovery_required")
    );

    // The holder let go by an ordinary release, which closed the turn with
    // an unknown outcome as abandoned. That closure is in the child's feed,
    // so the retry settles the child from it (spec 03 section 14.2),
    // although the head it reopens is quiescent.
    held.release().await.unwrap();
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], true);
    assert_eq!(receipt["status"], "interrupted", "{receipt}");
    assert!(receipt["failure_kind"].is_null(), "{receipt}");
}

/// A refused tree publish leaves the tree exactly as it was and is reported
/// as `recovery_storage_unavailable`; the retry still settles the child from
/// the abandoned turn the first reopen observed, not as a quiescent head.
#[tokio::test]
async fn a_refused_publish_changes_nothing_and_the_retry_still_reports_the_abandonment() {
    let fixture = Fixture::new("recover-publish");
    let id = fixture.stuck_child().await;
    let before = fixture.snapshot(&id);
    fixture.store.refuse.store(true, Ordering::SeqCst);
    let (succeeded, refused) = fixture.recover_agent(&id).await;
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "recovery_storage_unavailable", "{refused}");
    let after = fixture.snapshot(&id);
    assert_eq!(before.1.status, after.1.status);
    assert_eq!(before.2, after.2);
    assert_eq!(
        fixture.failure_kind(&id).as_deref(),
        Some("turn_recovery_required")
    );
    fixture.store.refuse.store(false, Ordering::SeqCst);

    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["status"], "interrupted", "{receipt}");
    assert!(receipt["failure_kind"].is_null(), "{receipt}");
}

/// A recovery and the turn waiter's own late failure report settle one
/// attempt once: while the waiter recycles the child, `recover_agent` is
/// refused as the owner's; after the waiter settled, the recovery is a
/// no-op; and a waiter report that arrives after a recovery changes nothing.
#[tokio::test]
async fn a_recovery_and_the_waiter_settle_an_attempt_once() {
    let fixture = Fixture::new("recover-interleave");
    let id = fixture.stuck_child().await;
    let attempt_id = fixture
        .runtime
        .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
        .unwrap();

    // The waiter is mid-recycle: it holds the child until it has settled.
    let recycling = fixture.runtime.mark_recycling(&id);
    let recover = |key: &'static str| {
        let tree_id = fixture.tree_id.clone();
        let id = id.clone();
        async move {
            crate::hosted::agent::invoke_topology_tool_on_hub(
                &tree_id,
                None,
                "recover_agent",
                &json!({ "agent_id": id }),
                key,
            )
            .await
            .unwrap()
        }
    };
    let refused = recover("recover:interleave-owner").await;
    assert!(!refused.succeeded);
    let detail: serde_json::Value = serde_json::from_str(&refused.detail).unwrap();
    assert_eq!(code(&detail), "recovery_owner_live", "{detail}");
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (attempt_id, id) = (attempt_id.clone(), id.clone());
            move |tree| {
                tree.recover_host_decision(
                    &id,
                    &attempt_id,
                    RecoveryResolution::TurnAbandoned {
                        message: "the waiter's recycle abandoned it".into(),
                    },
                )
                .map(|_| ())
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    drop(recycling);
    let receipt = recover("recover:interleave").await;
    assert!(receipt.succeeded, "{}", receipt.detail);
    let receipt: serde_json::Value = serde_json::from_str(&receipt.detail).unwrap();
    assert_eq!(receipt["recovered"], false);

    let revision = fixture.runtime.read(|tree| tree.revision).unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "late waiter".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::Failed);
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some(TURN_ABANDONED));
    assert_eq!(
        fixture.runtime.read(|tree| tree.revision).unwrap(),
        revision
    );
}

async fn interrupted_adopt(fixture: &Fixture) -> String {
    let id = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &SpawnAgentRequest::test_named("implement", Tier::Mutate, "implement", "work")
                    .with_fork(),
                None,
            )
            .map(|spawned| spawned.agent_id)
            .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let sessions = fixture.sessions();
    let (session, handle, _) = fixture.start_failing_turn(&sessions, &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    fixture.bind_turn(&id, &session.locator(), handle.turn_id());
    session.release().await.unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_completed(&id)
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let candidate = fixture
        .runtime
        .read(|tree| tree.attempt(&id).unwrap().candidate_id.clone())
        .unwrap()
        .expect("the completed attempt was sealed");
    // The adopt starts and the process is lost before it lands: its effects
    // are never run, and the retirement is left unresolved.
    let ((), _abandoned) = fixture
        .runtime
        .driver()
        .mutate_borrowed_for_test(|tree| {
            tree.begin_adopt_for_test(
                "root",
                &AdoptCandidateRequest {
                    revert: false,
                    accept_conflicts: false,
                    candidate_id: candidate,
                    expected_target: None,
                    evidence: None,
                },
            )
            .unwrap();
            tree.record_host_retirement(&id, "the process was lost mid-adopt".into())
                .and_then(|value| tree.fold_due(&id).map(|_| value))
                .unwrap();
            tree.acknowledge_revision(fixture.store.save_in_custody(tree).unwrap());
            *tree =
                ProductAgentTree::reopen(fixture.store.load(&fixture.tree_id).unwrap().unwrap());
            tree.set_vcs(fixture.vcs.clone());
        })
        .await
        .unwrap();

    id
}

#[tokio::test]
async fn recovery_pass_keeps_a_genuinely_interrupted_adopt_ambiguous() {
    let fixture = Fixture::new("recover-adopt-pass");
    let id = interrupted_adopt(&fixture).await;
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert_eq!(report.recovered, [] as [String; 0]);
    assert_eq!(report.close.len(), 1);
    assert_eq!(report.close[0].0, id);
    assert_eq!(
        report.close[0].1.code,
        TopologyErrorCode::RecoveryVcsAmbiguous
    );
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
}

/// An interrupted adopt behind a session failure: `recover_agent` settles the
/// session part and says what remains; a repeat is `recovery_vcs_ambiguous`;
/// `close_agent` ends the node and frees its slot.
#[tokio::test]
async fn an_interrupted_adopt_settles_its_session_then_closes() {
    let fixture = Fixture::new("recover-adopt");
    let id = interrupted_adopt(&fixture).await;

    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], true);
    assert_eq!(receipt["status"], "recovery_required");
    assert!(
        receipt["workspace_recovery"]
            .as_str()
            .is_some_and(|reason| reason.contains("close_agent")),
        "{receipt}"
    );
    let (succeeded, refused) = fixture.recover_agent(&id).await;
    assert!(!succeeded);
    assert_eq!(code(&refused), "recovery_vcs_ambiguous", "{refused}");

    let before = fixture.live_nodes();
    let (succeeded, closed) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(succeeded, "{closed}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.live_nodes() + 1, before);
}

/// `recover_agent` is the operator's, never a model tool: no node's catalog
/// offers it, the JSONL call runs on the operator's port whichever node it
/// names as caller, and the root is not recovered as a child.
#[tokio::test]
async fn recover_agent_is_the_operators_and_no_model_tool() {
    let fixture = Fixture::new("recover-authority");
    let id = fixture.stuck_child().await;
    let sibling = fixture.spawn();
    for caller in ["root", sibling.as_str()] {
        let offered = fixture
            .runtime
            .read(|tree| tree.compiled_tool_names(caller).unwrap())
            .unwrap();
        assert!(!offered.contains(&"recover_agent"), "{caller}: {offered:?}");
    }
    let root = crate::hosted::agent::invoke_topology_tool_on_hub(
        &fixture.tree_id,
        None,
        "recover_agent",
        &json!({ "agent_id": "root" }),
        "recover:root",
    )
    .await
    .unwrap();
    assert!(!root.succeeded);
    assert!(root.detail.contains("grant_denied"), "{}", root.detail);
    let receipt = crate::hosted::agent::invoke_topology_tool_on_hub(
        &fixture.tree_id,
        Some(&sibling),
        "recover_agent",
        &json!({ "agent_id": id }),
        "recover:sibling",
    )
    .await
    .unwrap();
    assert!(receipt.succeeded, "{}", receipt.detail);
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
}

/// Installs a child binding agent construction refuses before it writes
/// anything, the way the A2 `read-execute` reviewer's unadmitted projection
/// was refused.
fn install_construction_refused_binding(
    fixture: &Fixture,
) -> crate::hosted::runtime::test_kit::ChildRuntimeGuard {
    let workspace = fixture.root.path().to_path_buf();
    let evidence = fixture.evidence.clone();
    fixture.binding.install(Arc::new(move |_, _, _| {
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &evidence)
                .map_err(|error| error.to_string())?;
        plakous_offline_crash_harness::construction_refused_runtime_binding(&workspace, controller)
            .map_err(|error| error.to_string())
    }))
}

/// A spawn whose create construction refused created nothing, so the spawn
/// is a definite refusal (the node fails as `spawn_refused`), not a startup
/// left for recovery that no replay can ever settle.
#[tokio::test]
async fn a_create_refused_before_it_wrote_anything_is_a_definite_spawn_refusal() {
    let fixture = Fixture::new("spawn-create-refused");
    let _refused = install_construction_refused_binding(&fixture);
    let spawned = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let operation = spawn_child_operation_id(&fixture.tree_id, &spawned.agent_id).unwrap();
    let start = crate::hosted::agent_tree_tools::SpawnStart {
        path: fixture.root.path().display().to_string(),
        spawned,
        description: "review".into(),
        prompt: "review the diff".into(),
        output_schema_json: "{}".into(),
        turn_token: 1,
        tier: Tier::ReadOnly,
        account: "claude/frozen".into(),
        tuple_id: "claude-opus-5-5".into(),
        effort: None,
    };
    let created = crate::hosted::agent::children::create_spawned_child_session(
        &fixture.parent,
        &start,
        tokio::time::Instant::now() + Duration::from_secs(120),
    )
    .await;
    let message = match created {
        Err(crate::hosted::agent_tree_tools::SpawnBindError::Refused(message)) => message,
        Err(crate::hosted::agent_tree_tools::SpawnBindError::RecoveryRequired {
            message, ..
        }) => {
            panic!("a create that wrote nothing was left for recovery: {message}")
        }
        Ok(_) => panic!("a construction-refused binding created a session"),
    };
    assert!(
        message
            .diagnostic
            .as_str()
            .contains("child session could not be created (Revalidation)"),
        "{message}"
    );
    assert_eq!(
        fixture
            .sessions()
            .accepted_create(&operation)
            .await
            .unwrap(),
        None
    );
}

/// A startup whose create never produced a session (no locator, no session
/// for the spawn's deterministic create, and the replayed create refused
/// again) has nothing to reopen. Recovery settles it `failed` as
/// `spawn_refused` instead of refusing `recovery_session_unavailable`
/// forever; the node is then idle, `wait_agent` answers, and `close_agent`
/// ends it.
#[tokio::test]
async fn a_startup_whose_create_never_produced_a_session_settles_failed_and_closes() {
    let fixture = Fixture::new("recover-never-created");
    let _refused = install_construction_refused_binding(&fixture);
    let id = fixture.spawn();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_host_retirement(
                    &id,
                    "startup Creating: child session could not be created (Revalidation)".into(),
                )
                .and_then(|value| tree.fold_due(&id).map(|_| value))
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    assert!(fixture.locator(&id).is_none());

    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], json!(true), "{receipt}");
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
    assert_eq!(fixture.status(&id), NodeStatus::Failed);
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Failed);
    assert!(fixture.locator(&id).is_none(), "no session was bound");
    let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
    assert_eq!(
        fixture
            .sessions()
            .accepted_create(&operation)
            .await
            .unwrap(),
        None
    );

    let (waited, receipt) = fixture
        .invoke("wait_agent", json!({ "agent_ids": [id], "timeout_ms": 1 }))
        .await;
    assert!(waited, "{receipt}");
    let (closed, receipt) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(closed, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.dispatches(), 0);
}

#[tokio::test]
async fn close_settles_a_legacy_runner_read_failure_without_replaying_create() {
    let fixture = Fixture::new("close-runner-create-refused");
    let id = fixture.spawn();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_host_retirement(&id, LEGACY_RUNNER_READ_FAILURE.into())
                    .and_then(|()| tree.fold_due(&id).map(|_| ()))
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    // The tree-only close has no runtime evidence and must preserve the fault.
    let kept = fixture
        .runtime
        .read(|tree| {
            tree.clone()
                .close_agent(
                    "root",
                    &crate::orchestration::protocol::AttemptScopedRequest {
                        agent_id: id.clone(),
                        expected_attempt_id: None,
                    },
                    None,
                )
                .unwrap()
        })
        .unwrap();
    assert_eq!(kept, [(id.clone(), NodeStatus::RecoveryRequired)]);
    let (closed, receipt) = fixture.invoke("close_agent", json!({"agent_id": id})).await;
    assert!(closed, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
    assert!(fixture.locator(&id).is_none());
    let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
    assert_eq!(
        fixture
            .sessions()
            .accepted_create(&operation)
            .await
            .unwrap(),
        None
    );
    assert_eq!(fixture.dispatches(), 0);
}

const LEGACY_RUNNER_READ_FAILURE: &str = concat!(
    "startup Creating: child session could not be created (Internal): ",
    "runner fixture did not answer the job read: the runner is unavailable: ",
    "the runner did not answer the owner transfer"
);

#[tokio::test]
async fn close_tombstones_unstarted_spawn_and_resumes_interrupted_retirement() {
    for cut in ["before", "archived", "deleted"] {
        let fixture = Fixture::new(&format!("retire-unstarted-{cut}"));
        let id = fixture.spawn();
        let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
        let sessions = fixture.sessions();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                operation.clone(),
                fixture.binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("expected an accepted create");
        };
        let locator = session.release().await.unwrap();
        assert_eq!(
            sessions.inspect_spawn_genesis(&operation).await.unwrap(),
            SpawnGenesis::Unstarted { revision: 0 }
        );
        fixture
            .runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    tree.record_host_retirement(
                        &id,
                        LEGACY_RUNNER_READ_FAILURE
                            .strip_prefix("startup Creating: ")
                            .unwrap()
                            .into(),
                    )
                    .and_then(|()| tree.fold_due(&id).map(|_| ()))
                    .map_err(|error| error.message)?;
                    if cut != "before" {
                        let attempt = tree.attempt(&id).unwrap().attempt_id.clone();
                        tree.record_unstarted_retirement(&id, &attempt, 0)
                            .map_err(|error| error.message)?;
                    }
                    Ok(())
                }
            })
            .await
            .unwrap();
        match cut {
            "archived" => {
                sessions.archive(locator).await.unwrap();
            }
            "deleted" => {
                sessions.retire_child_session(locator, 0).await.unwrap();
            }
            _ => {}
        }
        let (closed, receipt) = fixture.invoke("close_agent", json!({"agent_id": id})).await;
        assert!(closed, "{cut}: {receipt}");
        assert_eq!(fixture.status(&id), NodeStatus::Closed);
        assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
        assert!(fixture.locator(&id).is_none());
        assert_eq!(fixture.dispatches(), 0);
        let db = rusqlite::Connection::open(fixture.database()).unwrap();
        let tombstoned = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1 AND reclaimed_checkpoints=1)
                AND NOT EXISTS(SELECT 1 FROM sessions WHERE session_id=?1)",
            [locator.session_id().to_string()], |row| row.get::<_, bool>(0),
        ).unwrap();
        assert!(tombstoned, "{cut}");
    }
}

#[tokio::test]
async fn close_and_recovery_refuse_non_genesis_evidence_without_settling() {
    for case in ["started", "leased", "archived"] {
        let fixture = Fixture::new(&format!("refuse-unstarted-{case}"));
        let id = fixture.spawn();
        let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
        let sessions = fixture.sessions();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                operation.clone(),
                fixture.binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("expected an accepted create");
        };
        let held = match case {
            "leased" => Some(session),
            "started" => {
                session
                    .agent()
                    .prompt("start work")
                    .await
                    .unwrap()
                    .result()
                    .await
                    .unwrap();
                session.release().await.unwrap();
                None
            }
            _ => {
                let locator = session.release().await.unwrap();
                sessions.archive(locator).await.unwrap();
                None
            }
        };
        fixture
            .runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    tree.record_host_retirement(&id, LEGACY_RUNNER_READ_FAILURE.into())
                        .and_then(|()| tree.fold_due(&id).map(|_| ()))
                        .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();

        let locator = AgentSessions::genesis_locator_for(&operation).unwrap();
        let db = rusqlite::Connection::open(fixture.database()).unwrap();
        let counts = || {
            db.query_row(
                "SELECT archived,feed_tail,
                        (SELECT count(*) FROM archive_receipts WHERE session_id=?1),
                        (SELECT count(*) FROM delete_tombstones WHERE session_id=?1),
                        (SELECT count(*) FROM create_receipts WHERE session_id=?1)
                 FROM sessions WHERE session_id=?1",
                [locator.session_id().to_string()],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .unwrap()
        };
        let before = counts();
        let revision = tree_revision(&fixture);
        let dispatches = fixture.dispatches();
        let assert_unmodified = || {
            assert_eq!(tree_revision(&fixture), revision, "{case}");
            assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired, "{case}");
            assert_eq!(
                fixture.failure_kind(&id).as_deref(),
                Some("session_retirement"),
                "{case}"
            );
            assert!(fixture.locator(&id).is_none(), "{case}");
            assert_eq!(counts(), before, "{case}");
            assert_eq!(fixture.dispatches(), dispatches, "{case}");
        };
        let (recovered, refusal) = fixture.recover_agent(&id).await;
        assert!(!recovered, "{case}: {refusal}");
        assert!(
            refusal
                .to_string()
                .contains("does not prove an unstarted create"),
            "{case}: {refusal}"
        );
        assert_unmodified();
        let (closed, refusal) = fixture
            .invoke("close_agent", json!({ "agent_id": id }))
            .await;
        assert!(!closed, "{case}: {refusal}");
        assert!(
            refusal
                .to_string()
                .contains("does not prove an unstarted create"),
            "{case}: {refusal}"
        );
        assert_unmodified();
        if let Some(session) = held {
            session.release().await.unwrap();
        }
    }
}

#[tokio::test]
async fn recovery_waits_for_the_runner_before_unminting_the_childs_own_copy() {
    use crate::hosted::occupancy_vcs::fake::FakeOp;
    use crate::orchestration::protocol::WorkspaceStatus;

    let fixture = Fixture::with_runner(
        "recover-runner-copy",
        ModelErrorKind::OutcomeUnknown,
        Some("runner"),
    );
    let (id, workspace, path) = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            let child = tree
                .spawn_agent(
                    "root",
                    &SpawnAgentRequest::test_named("implement", Tier::Mutate, "implement", "work")
                        .with_fork(),
                    None,
                )
                .map_err(|error| error.message)?;
            let node = tree.node(&child.agent_id).unwrap();
            assert_eq!(node.placement.runner_id.as_deref(), Some("runner"));
            let path = node.path.clone();
            assert_eq!(
                tree.workspace(&child.workspace.id).unwrap().owner_agent_id,
                "root"
            );
            tree.record_host_retirement(&child.agent_id, LEGACY_RUNNER_READ_FAILURE.into())
                .and_then(|()| tree.fold_due(&child.agent_id).map(|_| ()))
                .map_err(|error| error.message)?;
            Ok((child.agent_id, child.workspace.id, path))
        })
        .await
        .unwrap();
    fixture.vcs.set_placement_ready(path.clone(), false);
    let (succeeded, refusal) = fixture.recover_agent(&id).await;
    assert!(!succeeded, "{refusal}");
    assert!(
        refusal
            .to_string()
            .contains("child copy placement is unavailable; cleanup is deferred"),
        "{refusal}"
    );
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.workspace(&workspace).unwrap().status)
            .unwrap(),
        WorkspaceStatus::Active
    );
    assert!(fixture.vcs.calls_of(FakeOp::Unmint).is_empty());

    fixture.vcs.set_placement_ready(path, true);
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Failed);
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.workspace(&workspace).unwrap().status)
            .unwrap(),
        WorkspaceStatus::Discarded
    );
    assert_eq!(fixture.vcs.calls_of(FakeOp::Unmint).len(), 1);
    assert!(fixture.vcs.calls_of(FakeOp::Seal).is_empty());
    assert_eq!(fixture.dispatches(), 0);
}

#[tokio::test]
async fn a_runner_job_attachment_failure_can_leave_a_hidden_genesis() {
    use plakous::tools::{ExecutionBackendError, JobHost, JobOwner, JoinedSessionsPort};
    struct Unavailable;
    impl JobHost for Unavailable {
        fn service(&self, _: plakous::model::LineId) -> Option<JoinedSessionsPort> {
            None
        }
        fn attach(
            &self,
            _: JobOwner,
            _: JoinedSessionsPort,
        ) -> Result<JoinedSessionsPort, ExecutionBackendError> {
            Err(ExecutionBackendError::stale_job_owner())
        }
    }
    let fixture = Fixture::new("hidden-runner-create");
    let id = fixture.spawn();
    let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
    let sessions = fixture.sessions();
    let Err(error) = sessions
        .create(CreateSessionRequest::new(
            operation.clone(),
            fixture.binding().with_job_host(Arc::new(Unavailable)),
        ))
        .await
    else {
        panic!("job attachment should have failed");
    };
    assert_eq!(
        error.kind(),
        plakous::sessions::AgentSessionsErrorKind::Internal
    );
    let receipt = sessions.accepted_create(&operation).await.unwrap();
    assert_eq!(
        receipt,
        Some(AgentSessions::genesis_locator_for(&operation).unwrap())
    );
    assert!(fixture.locator(&id).is_none());
    assert_eq!(fixture.dispatches(), 0);
}

/// A node recovery settled `spawn_refused` never produced a session, so a
/// `followup` has nothing to run in: it is refused at admission with
/// `followup_closed` (not admitted and then failed closed at delivery, which
/// would consume the brief and put the node back to `recovery_required`). The
/// node stays failed and closable.
#[tokio::test]
async fn followup_to_a_never_created_child_is_refused_and_the_node_stays_closable() {
    let fixture = Fixture::new("followup-never-created");
    let refused = install_construction_refused_binding(&fixture);
    let id = fixture.spawn();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_host_retirement(
                    &id,
                    "startup Creating: child session could not be created (Revalidation)".into(),
                )
                .and_then(|value| tree.fold_due(&id).map(|_| value))
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
    assert_eq!(fixture.status(&id), NodeStatus::Failed);

    // Even with a working binding (the refusal is gone), the node has no
    // session to re-task.
    drop(refused);
    let workspace = fixture.root.path().to_path_buf();
    let evidence = fixture.evidence.clone();
    let _working = fixture.binding.install(Arc::new(move |_, _, _| {
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &evidence)
                .map_err(|error| error.to_string())?;
        projected_terminal_failure_runtime_binding(
            &workspace,
            controller,
            ModelErrorKind::OutcomeUnknown,
        )
        .map_err(|error| error.to_string())
    }));

    let (sent, receipt) = fixture
        .invoke(
            "send_agent_message",
            json!({ "agent_id": id, "message": "try again", "purpose": "followup" }),
        )
        .await;
    assert!(
        !sent,
        "a never-created child cannot be re-tasked: {receipt}"
    );
    assert_eq!(code(&receipt), "followup_closed", "{receipt}");
    assert!(
        receipt["message"]
            .as_str()
            .is_some_and(|message| message.contains("never produced a session")),
        "{receipt}"
    );
    assert_eq!(fixture.status(&id), NodeStatus::Failed);
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Failed);
    assert_eq!(fixture.failure_kind(&id).as_deref(), Some("spawn_refused"));
    assert!(fixture.locator(&id).is_none());

    let (closed, receipt) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(closed, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.dispatches(), 0);
}

/// A `followup` whose Start finds the child's previous slot still retiring
/// is retried through the product deliverer once the slot is vacant: the new
/// attempt's turn is admitted and dispatched. It is never left unread under
/// a `started` receipt on an attempt nothing will start.
#[tokio::test]
async fn a_followup_while_the_previous_slot_retires_starts_once_it_is_vacant() {
    let fixture = Fixture::new("followup-retiring");
    // A native account, so the product composes the followup's Start.
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.pin_bind_hints_for_test(crate::hosted::orchestration::BindHints::from_names(
                &["claude"],
                &[],
            ));
            tree.pin_template(
                "review",
                crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model"),
            );
            Ok(())
        })
        .await
        .unwrap();
    let id = fixture.stuck_child().await;
    let (recovered, receipt) = fixture.recover_agent(&id).await;
    assert!(recovered, "{receipt}");
    // Interrupted with its attempt open; its turn then ends, so a followup
    // re-tasks it with a new attempt.
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_completed(&id)
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let interrupted = fixture
        .runtime
        .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
        .unwrap();
    let dispatched = fixture.dispatches();
    // The previous turn's live slot is still being released.
    let OpenSessionOutcome::Opened { session, .. } = fixture
        .sessions()
        .open(OpenSessionRequest::new(
            SessionOperationId::new("followup-retiring:previous").unwrap(),
            fixture.locator(&id).unwrap().parse().unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("the failed child's session reopens");
    };
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        fixture
            .runtime
            .try_occupy_live(
                id.clone(),
                Box::new(LateReleaseChild {
                    sessions: fixture.sessions(),
                    session,
                    turn: "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let retiring = tokio::spawn({
        let (runtime, id) = (fixture.runtime.clone(), id.clone());
        async move {
            crate::hosted::topology_runtime::retire_live(
                runtime.driver(),
                &runtime.live,
                &id,
                None,
                false,
            )
            .await
        }
    });
    entered.notified().await;
    let sent = tokio::spawn({
        let (tree_id, id) = (fixture.tree_id.clone(), id.clone());
        async move {
            crate::hosted::agent::invoke_topology_tool_on_hub(
                &tree_id,
                None,
                "send_agent_message",
                &json!({ "agent_id": id, "message": "try again", "purpose": "followup" }),
                "followup-retiring",
            )
            .await
            .unwrap()
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture
            .runtime
            .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
            .unwrap()
            == interrupted
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the followup is admitted");
    // Its first Start finds the slot retiring.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!sent.is_finished(), "the send waits for the slot");
    finish.notify_one();
    retiring.await.unwrap().unwrap();
    let receipt = tokio::time::timeout(Duration::from_secs(30), sent)
        .await
        .expect("the send returns")
        .unwrap();
    assert!(receipt.succeeded, "{}", receipt.detail);
    let delivery: serde_json::Value = serde_json::from_str(&receipt.detail).unwrap();
    assert_eq!(delivery["disposition"], "started", "{delivery}");
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.dispatches() == dispatched {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the followup's turn was admitted and dispatched");
}

/// Startup uncertainty: the create may or may not have run, and no locator
/// was published. Replaying the spawn's own create settles both cases: the
/// session is bound and the child interrupted, its attempt open.
#[tokio::test]
async fn startup_uncertainty_settles_through_the_spawns_create() {
    for present in [true, false] {
        let fixture = Fixture::new(if present {
            "recover-startup-present"
        } else {
            "recover-startup-absent"
        });
        let id = fixture.spawn();
        let created = if present {
            let CreateSessionOutcome::Created { session, .. } = fixture
                .sessions()
                .create(CreateSessionRequest::new(
                    spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
                    fixture.binding(),
                ))
                .await
                .unwrap()
            else {
                panic!("created session required")
            };
            Some(session.release().await.unwrap())
        } else {
            None
        };
        fixture
            .runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    tree.record_host_retirement(
                        &id,
                        "startup Creating: child session could not be created".into(),
                    )
                    .and_then(|value| tree.fold_due(&id).map(|_| value))
                    .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        assert!(fixture.locator(&id).is_none());

        let (succeeded, receipt) = fixture.recover_agent(&id).await;
        assert!(succeeded, "{receipt}");
        assert_eq!(fixture.failure_kind(&id), None);
        assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
        assert_eq!(fixture.attempt_status(&id), AttemptStatus::Running);
        let bound: SessionLocator = fixture.locator(&id).unwrap().parse().unwrap();
        if let Some(created) = created {
            assert_eq!(
                bound.session_id(),
                created.session_id(),
                "the replay found the session the spawn created"
            );
        }
        assert_eq!(fixture.dispatches(), 0);
    }
}

/// Lost locator publication must reconstruct before the real child binder runs.
#[tokio::test]
async fn publication_cut_reconstructs_child_before_binding_and_new_children_use_current_sidecar() {
    use plakous_offline_crash_harness::script::ScriptPlan;
    use plakous_offline_crash_harness::scripted_code_mode_runtime_binding;

    struct Current(PathBuf);
    impl plakous::tools::SidecarLocator for Current {
        fn javascript_host(&self) -> Result<PathBuf, String> {
            Ok(self.0.clone())
        }
        fn python_host(&self) -> Result<PathBuf, String> {
            Err("not a Python fixture".into())
        }
    }
    let mut fixture = Fixture::new("publication-cut-sidecar");
    let historical = fixture.root.path().join("historical-host");
    let current = fixture.root.path().join("current-host");
    std::fs::write(&historical, b"historical worker").unwrap();
    std::fs::write(&current, b"changed current worker").unwrap();
    let historical = historical.canonicalize().unwrap();
    let current = current.canonicalize().unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&observed);
    let workspace = fixture.root.path().to_path_buf();
    let controller =
        BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &fixture.evidence)
            .unwrap();
    let script = Arc::new(serde_json::from_value::<ScriptPlan>(json!({"version": 1})).unwrap());
    let _binding = fixture.binding.install(Arc::new(move |_, _, roots| {
        let path = roots.sidecars().javascript_host()?;
        seen.lock().unwrap().push(path.clone());
        scripted_code_mode_runtime_binding(
            &workspace,
            controller.clone(),
            Arc::clone(&script),
            Arc::new(AtomicU64::new(0)),
            &path,
            None,
        )
        .map_err(|error| error.to_string())
    }));
    let SpawnParent::Api(spec) = &mut fixture.parent else {
        panic!("API fixture")
    };
    spec.state_roots = spec
        .state_roots
        .clone()
        .with_test_sidecars(Arc::new(Current(historical.clone())));
    let id = fixture.spawn();
    let operation = spawn_child_operation_id(&fixture.tree_id, &id).unwrap();
    let sessions = fixture.sessions();
    let binding = child_session_runtime_binding(
        &fixture.parent,
        &id,
        fixture.root.path().to_str().unwrap(),
        None,
        None,
        None,
        false,
        super::super::SessionToolFence::Full,
        None,
        None,
    )
    .await
    .unwrap();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(operation.clone(), binding))
        .await
        .unwrap()
    else {
        panic!("created child required")
    };
    let created = session.release().await.unwrap();
    assert!(fixture.locator(&id).is_none(), "publication cut");
    let SpawnParent::Api(spec) = &mut fixture.parent else {
        panic!("API fixture")
    };
    spec.state_roots = spec
        .state_roots
        .clone()
        .with_test_sidecars(Arc::new(Current(current.clone())));
    let port = ParentSessionPort {
        parent: fixture.parent.clone(),
    };
    let ReplayedCreate::Session(recovered) = port
        .replay_create(&fixture.runtime, &id)
        .await
        .unwrap_or_else(|error| panic!("{}", error.error.message))
    else {
        panic!("the replay found no session")
    };
    assert_eq!(recovered, created.to_string());

    // An own-child exact reopen retains its recorded artifact. A genuinely new
    // child of that pinned parent must instead compile against today's sidecar.
    let SpawnParent::Api(spec) = &mut fixture.parent else {
        panic!("API fixture")
    };
    spec.state_roots = spec
        .state_roots
        .clone()
        .for_exact_reopen(&sessions, created)
        .await
        .unwrap();
    let own = child_session_runtime_binding(
        &fixture.parent,
        &id,
        fixture.root.path().to_str().unwrap(),
        None,
        None,
        None,
        true,
        super::super::SessionToolFence::Full,
        Some(
            sessions
                .created_request_output_bound(created)
                .await
                .unwrap(),
        ),
        None,
    )
    .await
    .unwrap();
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:own-child").unwrap(),
            created,
            own,
        ))
        .await
        .unwrap()
    else {
        panic!("exact own child open")
    };
    assert_eq!(session.release().await.unwrap(), created);
    let new_id = fixture.spawn();
    let ReplayedCreate::Session(new_locator) = ParentSessionPort {
        parent: fixture.parent.clone(),
    }
    .replay_create(&fixture.runtime, &new_id)
    .await
    .unwrap_or_else(|error| panic!("{}", error.error.message)) else {
        panic!("the replay created no session")
    };
    assert_ne!(new_locator, recovered);
    assert_eq!(
        *observed.lock().unwrap(),
        [
            historical.clone(),
            historical.clone(),
            historical.clone(),
            current
        ]
    );
    assert_eq!(fixture.dispatches(), 0);

    std::fs::remove_file(&historical).unwrap();
    let error = sessions
        .created_composition_artifact(created)
        .await
        .expect_err("missing recorded evaluator must refuse reopen");
    let refusal = crate::hosted::agent::CodingSessionOpenFailure::from(error);
    let message = refusal.failure.message();
    assert!(message.contains("export using the writing build"));
    assert!(
        matches!(refusal.failure.advice(), Some(plakous_host_protocol::refusal::RefusalAdvice::ExportSession {session_id}) if session_id.to_string() == created.session_id().to_string())
    );
    assert!(!message.contains("<id>"));
    assert_eq!(fixture.dispatches(), 0);
}

/// A session port that records what it was asked and refuses.
#[derive(Default)]
struct RefusingPort {
    reopens: AtomicUsize,
    creates: AtomicUsize,
    reopen_error: Mutex<Option<TopologyError>>,
    terminal: AtomicBool,
}

impl ChildSessionPort for RefusingPort {
    fn reopen<'a>(&'a self, _: &'a str, _: &'a str, _: &'a str) -> PortFuture<'a, ChildReopened> {
        self.reopens.fetch_add(1, Ordering::SeqCst);
        let error = self.reopen_error.lock().unwrap().clone();
        let terminal = self.terminal.load(Ordering::SeqCst);
        Box::pin(async move {
            Err(PortRefusal {
                error: error.unwrap_or_else(|| session_refusal("the port was asked to reopen")),
                disposition: if terminal {
                    RefusalDisposition::Close
                } else {
                    RefusalDisposition::Retry
                },
            })
        })
    }

    fn replay_create<'a>(
        &'a self,
        _: &'a ProductTopologyRuntime,
        _: &'a str,
    ) -> PortFuture<'a, ReplayedCreate> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(session_refusal("the port was asked to create").into()) })
    }
}

/// A refusal settles nothing and records nothing on the node, whether it
/// comes from `recover_child` or from the pass.
#[tokio::test]
async fn a_refusal_records_nothing_on_the_node() {
    let fixture = Fixture::new("recover-effect");
    let id = fixture.stuck_child().await;
    let port = RefusingPort::default();
    *port.reopen_error.lock().unwrap() = Some(refusal(
        TopologyErrorCode::RecoveryEffectEvidenceRefused,
        "the child's head needs executor effect evidence this host does not hold",
    ));
    let before = fixture.snapshot(&id);
    let error = recover_child(&fixture.runtime, &port, &id, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::RecoveryEffectEvidenceRefused);
    assert_eq!(fixture.snapshot(&id), before);

    let report = recover_unresolved_children(&fixture.runtime, &port).await;
    assert_eq!(report.refused.len(), 1);
    assert_eq!(
        report.refused[0].1.code,
        TopologyErrorCode::RecoveryEffectEvidenceRefused
    );
    assert_eq!(fixture.snapshot(&id), before);
}

async fn missing_session_child(fixture: &Fixture) -> String {
    let id = fixture.spawn();
    let locator = SessionLocator::new(
        uuid::Uuid::new_v4().try_into().unwrap(),
        uuid::Uuid::new_v4().try_into().unwrap(),
        uuid::Uuid::new_v4().try_into().unwrap(),
    );
    fixture
        .runtime
        .mutate_then_emit_borrowed_for_test(false, |tree| {
            tree.bind_session_locator(&id, locator.to_string())
                .map_err(|error| error.message)?;
            tree.record_turn_failure(
                &id,
                crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                "lost turn".into(),
            )
            .map_err(|error| error.message)
        })
        .await
        .unwrap();
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::RecoveryRequired);
    id
}

#[tokio::test]
async fn a_closed_child_with_a_missing_session_is_quiet_across_reopen() {
    use crate::orchestration::store::SqliteTreeStore;

    let fixture = Fixture::new("closed-missing-session");
    let id = missing_session_child(&fixture).await;
    let database = fixture.root.path().join("tree.sqlite3");
    let store = Arc::new(SqliteTreeStore::open(&database).unwrap());
    fixture
        .runtime
        .read(|tree| {
            let mut tree = tree.clone();
            tree.acknowledge_revision(Revision::published(0));
            let _ = store.save_in_custody(&tree).unwrap();
        })
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    // A historical closed node can retain unresolved attempt rows.
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute(
            "UPDATE agent_nodes SET status='closed' WHERE agent_id=?1",
            [&id],
        )
        .unwrap();

    for _ in 0..2 {
        let persisted = store.load(&fixture.tree_id).unwrap().unwrap();
        let runtime = crate::hosted::topology_runtime::insert_root_with(
            fixture.tree_id.clone(),
            ProductAgentTree::reopen(persisted),
            store.clone(),
            None,
        )
        .await
        .unwrap();
        runtime.remember_rejoin_spec(Arc::new(fixture.parent.clone()));
        let report = recover_tree(&fixture.tree_id).await.unwrap();
        assert!(report.note().is_none(), "{report:?}");
        let busy = RefusingPort::default();
        *busy.reopen_error.lock().unwrap() = Some(refusal(
            TopologyErrorCode::RecoveryStorageUnavailable,
            "session store is busy",
        ));
        let report = recover_unresolved_children(&runtime, &busy).await;
        assert_eq!(
            report.note().unwrap(),
            format!("plakd: {id}: recovery_storage_unavailable — retry recovery")
        );
        runtime
            .read(|tree| {
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Closed);
                assert_eq!(
                    tree.attempt(&id).unwrap().status,
                    AttemptStatus::RecoveryRequired
                );
            })
            .unwrap();
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    }
}

#[tokio::test]
async fn an_open_child_with_a_missing_session_reports_closure() {
    let fixture = Fixture::new("open-missing-session");
    let id = missing_session_child(&fixture).await;
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert_eq!(
        report.note().unwrap(),
        format!("plakd: {id}: recovery_session_unavailable — close_agent")
    );
    assert!(report.refused.is_empty(), "{report:?}");
    let (closed, receipt) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(closed, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
}

/// Every typed reopen refusal maps to its one recovery code.
#[test]
fn reopen_refusals_map_to_exact_codes() {
    for (kind, expected) in [
        (
            ChildReopenErrorKind::LeaseHeld {
                retry_after_seconds: Some(30),
            },
            TopologyErrorCode::RecoveryLeaseHeld,
        ),
        (
            ChildReopenErrorKind::LeaseHeld {
                retry_after_seconds: None,
            },
            TopologyErrorCode::RecoveryLeaseHeld,
        ),
        (
            ChildReopenErrorKind::StorageUnavailable,
            TopologyErrorCode::RecoveryStorageUnavailable,
        ),
        (
            ChildReopenErrorKind::Incompatible,
            TopologyErrorCode::RecoverySessionUnavailable,
        ),
        (
            ChildReopenErrorKind::SessionMissing,
            TopologyErrorCode::RecoverySessionUnavailable,
        ),
        (
            ChildReopenErrorKind::SessionUnavailable,
            TopologyErrorCode::RecoverySessionUnavailable,
        ),
    ] {
        let error = reopen_refusal(ChildReopenError {
            advice: None,
            remedy: None,
            kind,
            message: "refused".into(),
        });
        assert_eq!(error.code, expected, "{kind:?}");
    }
}

/// A child whose turn this process still owns is not reopened under it.
#[tokio::test]
async fn a_live_owner_is_never_reopened_under() {
    let fixture = Fixture::new("recover-live");
    let id = fixture.spawn();
    // A startup past its caller's deadline: the node reads recovery-required
    // while this process's startup owner still holds the slot.
    let startup = fixture.runtime.reserve_startup(&id).await.unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_host_retirement(&id, "startup Starting: deadline".into())
                    .and_then(|value| tree.fold_due(&id).map(|_| value))
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let port = RefusingPort::default();
    let error = recover_child(&fixture.runtime, &port, &id, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::RecoveryOwnerLive);
    assert_eq!(port.reopens.load(Ordering::SeqCst), 0);
    assert_eq!(port.creates.load(Ordering::SeqCst), 0);
    drop(startup);
}

/// A refusal no retry can get past (here, a head that needs effect evidence
/// the host does not hold) does not strand the node: `list_agents` names
/// `close_agent`, the pass stops retrying it, and closing it settles the
/// attempt as failed with the refusal's code and frees its slot.
#[tokio::test]
async fn a_terminal_refusal_lets_close_agent_end_the_node() {
    let fixture = Fixture::new("recover-terminal");
    let id = fixture.stuck_child().await;
    let port = RefusingPort::default();
    *port.reopen_error.lock().unwrap() = Some(refusal(
        TopologyErrorCode::RecoveryEffectEvidenceRefused,
        "the child's head needs executor effect evidence this host does not hold",
    ));
    port.terminal.store(true, Ordering::SeqCst);
    let error = recover_child(&fixture.runtime, &port, &id, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::RecoveryEffectEvidenceRefused);
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    let (_, rows) = fixture.invoke("list_agents", json!({})).await;
    let row = rows["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agent_id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["remedy"], "close_agent", "{row}");
    let report = recover_unresolved_children(&fixture.runtime, &port).await;
    assert!(report.refused.is_empty() && report.recovered.is_empty());
    assert_eq!(port.reopens.load(Ordering::SeqCst), 1);

    let (closed, receipt) = fixture
        .invoke("close_agent", json!({ "agent_id": id }))
        .await;
    assert!(closed, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Closed);
    assert_eq!(fixture.attempt_status(&id), AttemptStatus::Failed);
    assert_eq!(
        fixture.failure_kind(&id).as_deref(),
        Some("recovery_effect_evidence_refused")
    );
}

#[tokio::test]
async fn owner_reopen_polls_a_reinstated_lease_with_a_new_operation_id() {
    use crate::hosted::agent::children::REOPEN_OPERATIONS;

    let fixture = Fixture::new("owner-reopen-lease-poll");
    let id = fixture.spawn();
    let (held, handle, _) = fixture.start_failing_turn(&fixture.sessions(), &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    let locator = held.locator();
    fixture.bind_turn(&id, &locator, handle.turn_id());
    held.release().await.unwrap();
    reinstate_released_lease(&fixture.database());

    let bindings = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&bindings);
    let database = fixture.database();
    let workspace = fixture.root.path().to_path_buf();
    let controller =
        BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &fixture.evidence)
            .unwrap();
    // Release only on the second binding: the first exact open must encounter
    // the still-unexpired lease and complete its owner's inner poll first.
    let _binding = fixture.binding.install(Arc::new(move |_, _, _| {
        if observed.fetch_add(1, Ordering::SeqCst) == 1 {
            release_reinstated_lease(&database);
        }
        projected_terminal_failure_runtime_binding(
            &workspace,
            controller.clone(),
            ModelErrorKind::OutcomeUnknown,
        )
        .map_err(|error| error.to_string())
    }));
    let (path, generation) = fixture
        .runtime
        .read(|tree| {
            (
                tree.node(&id).unwrap().path.display().to_string(),
                tree.host_generation,
            )
        })
        .unwrap();
    let started = tokio::time::Instant::now();
    let (reopened, operations) = REOPEN_OPERATIONS
        .scope(std::cell::RefCell::new(Vec::new()), async {
            let reopened = tokio::time::timeout(
                Duration::from_secs(20),
                reopen_spawned_child(
                    &fixture.parent,
                    &id,
                    &path,
                    &locator.to_string(),
                    "owner-lease-test",
                    ChildReopenMode::OWNER,
                ),
            )
            .await
            .expect("owner reopen must finish after the lease is released")
            .unwrap_or_else(|error| panic!("owner reopen must wait for the lease: {error:?}"));
            (reopened, REOPEN_OPERATIONS.with(std::cell::RefCell::take))
        })
        .await;
    assert!(started.elapsed() >= CHILD_LEASE_POLL);
    assert_eq!(bindings.load(Ordering::SeqCst), 2);
    let checkpoint = locator.checkpoint_id();
    assert_eq!(
        operations,
        [
            format!("plak:owner-lease-test:{id}:{generation}:{checkpoint}:0:0"),
            format!("plak:owner-lease-test:{id}:{generation}:{checkpoint}:0:1"),
        ]
    );
    let ChildReopen::Attached { session, recovered } = reopened else {
        panic!("owner reopen must recover and attach the session");
    };
    assert!(recovered.is_none(), "unknown work must not be redispatched");
    session.release().await.unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// A fenced child's turn waiter recycles the session outside the reattach
/// lock: while its reopen waits out a lease another process holds,
/// `recover_agent` and the recovery pass answer `recovery_owner_live` at
/// once instead of queueing behind it.
#[tokio::test]
async fn a_recycling_waiter_is_an_owner_that_recovery_never_waits_on() {
    let fixture = Fixture::new("recover-recycling");
    let id = fixture.spawn();
    let holder = fixture.sessions();
    let (held, handle, control) = fixture.start_failing_turn(&holder, &id).await;
    let turn = handle.turn_id();
    Fixture::await_unknown_outcome(&handle).await;
    let locator = held.locator();
    fixture.bind_turn(&id, &locator, turn);
    // The driver releases its lease on its own once the turn's outcome is
    // unknown, so `held` cannot be the holder. Another process is: its lease
    // is put back unexpired, and the waiter's recycle has to wait it out.
    held.release().await.unwrap();
    reinstate_released_lease(&fixture.database());
    let live = crate::hosted::agent::live::ChildActorHandle::new(
        &fixture.runtime.driver().release_owners(),
        AttachedCodingSession {
            output_bound_rederived: None,
            reachability_probe: None,
            sessions: fixture.sessions(),
            opened: None,
            recovered_turn: None,
            locator,
            topology_owner: None,
        },
        turn,
        control,
    );
    let watcher = live.watcher();
    assert!(
        fixture
            .runtime
            .try_occupy_live(id.clone(), Box::new(live))
            .await
            .is_ok()
    );
    watcher.watch(
        crate::hosted::agent::children::TurnWaiterRegistration::register(
            fixture.runtime.driver(),
            &id,
        )
        .await
        .unwrap(),
        Arc::clone(&fixture.runtime.live),
        None,
        None,
        handle,
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        while !fixture.runtime.is_recycling(&id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the waiter starts its recycle");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fixture.runtime.is_recycling(&id), "the recycle is waiting");

    let started = std::time::Instant::now();
    let (succeeded, refused) = fixture.recover_agent(&id).await;
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "recovery_owner_live", "{refused}");
    // The pass gets the reattach lock at once and leaves the child alone.
    let report = recover_tree(&fixture.tree_id).await.unwrap();
    assert!(report.recovered.is_empty(), "{report:?}");
    assert!(
        report
            .refused
            .iter()
            .all(|(_, error)| error.code == TopologyErrorCode::RecoveryOwnerLive),
        "{report:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "recovery waited {:?} behind the recycle",
        started.elapsed()
    );

    release_reinstated_lease(&fixture.database());
    tokio::time::timeout(Duration::from_secs(30), async {
        while fixture.runtime.is_recycling(&id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the waiter finishes its recycle once the lease is free");
}

#[test]
fn code_cell_scope_refusal_is_not_executor_evidence_refusal() {
    use plakous::sessions::SessionRecoveryAction::{
        EffectEvidenceRequired, EvaluationAbandonmentRequired, FinalizationRequired,
        ProvenNotDispatched, ProviderEvidenceRequired,
    };
    assert_eq!(
        recovery_required_code([
            ProvenNotDispatched,
            FinalizationRequired,
            EvaluationAbandonmentRequired
        ]),
        TopologyErrorCode::RecoverySessionUnavailable
    );
    assert_eq!(
        recovery_required_code([EffectEvidenceRequired]),
        TopologyErrorCode::RecoveryEffectEvidenceRefused
    );
    assert_eq!(
        recovery_required_code([ProviderEvidenceRequired]),
        TopologyErrorCode::RecoveryEffectEvidenceRefused
    );
}

#[tokio::test]
async fn fenced_waiter_recycle_of_quiescent_head_settles_as_failed() {
    submitted_fence_waiter("recover-quiescent-recycle", false, None, false).await;
}

#[tokio::test]
async fn submitted_lease_fence_does_not_complete() {
    submitted_fence_waiter(
        "recover-submitted-lease-fence",
        true,
        Some(crate::hosted::agent::children::recycle_tests::Fault::LeaseFence),
        false,
    )
    .await;
}

#[tokio::test]
async fn submitted_fence_that_restored_a_turn_does_not_complete() {
    submitted_fence_waiter(
        "recover-submitted-restored-turn",
        true,
        Some(crate::hosted::agent::children::recycle_tests::Fault::RestoredTurn),
        false,
    )
    .await;
}

#[tokio::test]
async fn submitted_fence_with_release_refusal_does_not_complete() {
    submitted_fence_waiter(
        "recover-submitted-release-refused",
        true,
        Some(crate::hosted::agent::children::recycle_tests::Fault::Release),
        false,
    )
    .await;
}

#[tokio::test]
async fn a_submitted_fence_completes_after_another_reader_projected_its_terminal() {
    submitted_fence_waiter("recover-submitted-already-projected", true, None, true).await;
}

async fn submitted_fence_waiter(
    name: &str,
    submitted: bool,
    fault: Option<crate::hosted::agent::children::recycle_tests::Fault>,
    preprojected: bool,
) {
    use crate::hosted::agent::children::{ChildFeedSource, recycle_tests};
    let fixture = Fixture::new(name);
    let id = fixture.spawn();
    let (held, handle, control) = fixture.start_failing_turn(&fixture.sessions(), &id).await;
    let turn = handle.turn_id();
    Fixture::await_unknown_outcome(&handle).await;
    let locator = held.release().await.unwrap();
    let locator = fixture.quiescent_after_reopen(locator).await;
    assert!(fixture.sessions().head_is_quiescent(locator).await.unwrap());
    fixture.bind_turn(&id, &locator, turn);
    if submitted {
        let child = id.clone();
        fixture
            .runtime
            .mutate_then_emit(false, move |tree| {
                let turn_token = tree.attempt(&child).unwrap().turn_token;
                tree.submit_result(
                    &child,
                    &crate::orchestration::protocol::SubmitResultRequest {
                        turn_token,
                        output_json: r#"{"ok":true}"#.into(),
                    },
                    None,
                )
                .map(|_| ())
                .map_err(|error| error.message)
            })
            .await
            .unwrap();
    }
    if preprojected {
        crate::hosted::agent::ledger::project_feed(
            &fixture.runtime,
            &id,
            &fixture.sessions(),
            locator.session_id(),
        )
        .await
        .unwrap();
        assert!(
            fixture
                .runtime
                .read(|tree| {
                    !tree.node(&id).unwrap().active_turn
                        && tree.attempt(&id).unwrap().turn_id.as_deref()
                            == Some(turn.to_string().as_str())
                })
                .unwrap()
        );
    }
    if let Some(fault) = fault {
        recycle_tests::install(fixture.runtime.driver(), fault);
    }
    let attached = AttachedCodingSession {
        output_bound_rederived: None,
        reachability_probe: None,
        sessions: fixture.sessions(),
        opened: None,
        recovered_turn: None,
        locator,
        topology_owner: None,
    };
    let feed = preprojected.then(|| ChildFeedSource::of(&attached));
    let live = crate::hosted::agent::live::ChildActorHandle::new(
        &fixture.runtime.driver().release_owners(),
        attached,
        turn,
        control,
    );
    let watcher = live.watcher();
    assert!(
        fixture
            .runtime
            .try_occupy_live(id.clone(), Box::new(live))
            .await
            .is_ok()
    );
    watcher.watch(
        crate::hosted::agent::children::TurnWaiterRegistration::register(
            fixture.runtime.driver(),
            &id,
        )
        .await
        .unwrap(),
        Arc::clone(&fixture.runtime.live),
        None,
        feed,
        handle,
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while fixture.runtime.live.lock().await.contains_key(&id)
            || fixture.runtime.is_recycling(&id)
            || fixture.status(&id) == NodeStatus::Running
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    match fault {
        Some(recycle_tests::Fault::Release) => {
            use plakous::sessions::feed::{FeedCursor, FeedPage, FeedPageRequest};

            assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
            let session = locator.session_id();
            let FeedPage::Records { tail, .. } = fixture
                .sessions()
                .feed_page(FeedPageRequest::after(FeedCursor::start(session)))
                .await
                .unwrap()
            else {
                panic!("the reopen ledger should still be retained");
            };
            fixture
                .runtime
                .read(|tree| {
                    let failure = tree.attempt(&id).unwrap().failure.as_ref().unwrap();
                    assert!(
                        failure.message.contains("reopened, but releasing"),
                        "{failure:?}"
                    );
                    assert_eq!(tree.feed_read_cursor(&session.to_string()), tail.get());
                })
                .unwrap();
        }
        None if submitted => {
            assert_eq!(fixture.status(&id), NodeStatus::Completed);
            assert_eq!(
                fixture
                    .runtime
                    .read(|tree| tree
                        .messages()
                        .values()
                        .filter(|mail| {
                            mail.from == id && mail.purpose == MessagePurpose::Result
                        })
                        .count())
                    .unwrap(),
                1
            );
        }
        _ => {
            assert_eq!(fixture.status(&id), NodeStatus::Failed);
            assert_eq!(fixture.failure_kind(&id).as_deref(), Some(TURN_ABANDONED));
        }
    }
}

async fn bind_recorded_lease_fence(fixture: &Fixture, id: &str) {
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("expected a child session");
    };
    let source = session.release().await.unwrap();
    let (locator, turn) =
        plakous_offline_crash_harness::seed_lease_fence(&fixture.database(), source)
            .await
            .unwrap();
    fixture.bind_turn(id, &locator, turn);
}

#[tokio::test]
async fn recorded_child_lease_fence_holds_then_continues_once() {
    let fixture = Fixture::new("recorded-child-lease-fence");
    let id = fixture.spawn();
    bind_recorded_lease_fence(&fixture, &id).await;
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "recorded lease fence".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    assert_eq!(continuation_decisions(&fixture), 0);
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.loss_continuation(&id).map(|held| held.state))
            .unwrap(),
        Some(crate::hosted::agent_tree::LossContinuationState::Held)
    );

    fixture.runtime.set_continue_after_loss(true);
    recover_tree(&fixture.tree_id).await;
    continuation_admitted(&fixture).await;
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_decisions(&fixture), 1);
    assert_eq!(continuation_commands(&fixture).len(), 1);
}

#[tokio::test]
async fn recover_agent_finalization_debt_settles_without_loss_continuation() {
    let fixture = Fixture::new("recover-finalization-debt-no-turn");
    let id = fixture.spawn();
    let (held, handle, _) = fixture.start_failing_turn(&fixture.sessions(), &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    let locator = held.release().await.unwrap();
    let locator = plakous_offline_crash_harness::seed_finalization_debt(
        &fixture.database(),
        locator,
        handle.turn_id(),
    )
    .await
    .unwrap();
    assert!(!fixture.sessions().head_is_quiescent(locator).await.unwrap());
    let debt = AgentSessions::inspect_recovery_sqlite(fixture.database(), locator)
        .unwrap()
        .expect("real Working head must have finalization obligations");
    assert_eq!(
        debt.phase(),
        plakous::sessions::SessionRecoveryPhase::Finalization
    );
    fixture.bind_turn(&id, &locator, handle.turn_id());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "delivered terminal with no unfinished work".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let (succeeded, receipt) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{receipt}");
    assert_eq!(receipt["recovered"], true);
    assert!(receipt["failure_kind"].is_null(), "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    assert!(
        fixture
            .runtime
            .read(|tree| tree.loss_continuation(&id).is_none())
            .unwrap()
    );
    let closed = fixture
        .runtime
        .read(|tree| tree.node(&id).unwrap().session_locator.clone().unwrap())
        .unwrap()
        .parse::<SessionLocator>()
        .unwrap();
    assert_ne!(closed.checkpoint_id(), locator.checkpoint_id());
    assert!(fixture.sessions().head_is_quiescent(closed).await.unwrap());
    assert!(
        AgentSessions::inspect_recovery_sqlite(fixture.database(), closed)
            .unwrap()
            .is_none()
    );
    let unchanged = fixture.quiescent_after_reopen(closed).await;
    assert_eq!(
        unchanged, closed,
        "second open must not write another checkpoint"
    );
    let (succeeded, repeated) = fixture.recover_agent(&id).await;
    assert!(succeeded, "{repeated}");
    assert_eq!(repeated["recovered"], false);
}

#[tokio::test]
async fn automatic_recovery_interrupts_a_followup_hold_without_an_admitted_start() {
    let fixture = Fixture::new("followup-hold-no-start");
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("new child session required")
    };
    let locator = session.release().await.unwrap();
    assert!(sessions.head_is_quiescent(locator).await.unwrap());
    mutate_and_publish(&fixture.runtime, &id, {
        let (id, locator) = (id.clone(), locator);
        move |tree| tree.record_child_session(&id, &locator.to_string())
    })
    .await
    .unwrap();
    let feed = read_tree_feed(&sessions, locator.session_id(), 0)
        .await
        .unwrap();
    mutate_and_publish(&fixture.runtime, &id, {
        let (feed, id) = (feed.clone(), id.clone());
        move |tree| feed.apply(tree, &id)
    })
    .await
    .unwrap();
    fixture
        .runtime
        .record_then_apply(&id, {
            let id = id.clone();
            move |tree| tree.record_host_cancellation(&id)
        })
        .await
        .unwrap();
    let opening = mutate_and_publish(&fixture.runtime, &id, {
        let id = id.clone();
        move |tree| {
            tree.send_agent_message(
                "root",
                &SendAgentMessageRequest {
                    acknowledge_recovery: None,
                    refresh: None,
                    agent_id: id.clone(),
                    message: "followup that never reached Start".into(),
                    purpose: Some(MessagePurpose::Followup),
                    priority: None,
                    in_reply_to: None,
                    output_schema_json: None,
                },
                None,
            )
        }
    })
    .await
    .unwrap();
    fixture
        .runtime
        .record_then_apply(&id, {
            let id = id.clone();
            move |tree| {
                tree.record_fault(&id, "followup Start submission outcome is unknown");
                tree.record_host_materialization(&id)
            }
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
    let opened = fixture
        .runtime
        .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
        .unwrap();
    let cursor = fixture
        .runtime
        .read(|tree| tree.feed_cursor(&locator.session_id().to_string()))
        .unwrap();
    let page = sessions
        .feed_page(plakous::sessions::feed::FeedPageRequest::after(
            plakous::sessions::feed::FeedCursor::new(
                locator.session_id(),
                plakous::sessions::feed::FeedSeq::new(cursor),
            ),
        ))
        .await
        .unwrap();
    assert!(
        matches!(page, plakous::sessions::feed::FeedPage::Records { records, .. } if records.is_empty())
    );
    let port = ParentSessionPort {
        parent: fixture.parent.clone(),
    };
    let report = recover_unresolved_children(&fixture.runtime, &port).await;
    assert_eq!(report.recovered, vec![id.clone()]);
    assert_eq!(report.refused, [] as [(String, TopologyError); 0]);
    assert_eq!(fixture.dispatches(), 0);
    fixture
        .runtime
        .read(|tree| {
            // Law L: the followup's attempt is kept and the child is
            // interrupted; nothing is reported for it.
            let attempt = tree.attempt(&id).unwrap();
            assert_eq!(attempt.attempt_id, opened);
            assert_eq!(attempt.status, AttemptStatus::Running);
            assert_eq!(attempt.failure, None);
            assert!(attempt.turn_id.is_none());
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
            assert!(matches!(
                tree.recovery_need(&id).unwrap(),
                RecoveryNeed::NotRequired
            ));
            assert!(!tree.pending_result_mail("root").iter().any(|mail| {
                let body: serde_json::Value = serde_json::from_str(&mail.body).unwrap();
                mail.from == id && body["attempt_id"] == opened.as_str()
            }));
        })
        .unwrap();
    let next = mutate_and_publish(&fixture.runtime, &id, {
        let id = id.clone();
        move |tree| {
            tree.send_agent_message(
                "root",
                &SendAgentMessageRequest {
                    acknowledge_recovery: None,
                    refresh: None,
                    agent_id: id.clone(),
                    message: "new followup only".into(),
                    purpose: Some(MessagePurpose::Followup),
                    priority: None,
                    in_reply_to: None,
                    output_schema_json: None,
                },
                None,
            )
        }
    })
    .await
    .unwrap();
    let replay_feed = read_tree_feed(&sessions, locator.session_id(), 0)
        .await
        .unwrap();
    fixture
        .runtime
        .read(|tree| {
            assert_ne!(tree.attempt(&id).unwrap().attempt_id, opened);
            // The interrupted followup's brief was never delivered, so it
            // waits with the new one rather than being dropped.
            assert_eq!(
                tree.pending_mail(&id)
                    .iter()
                    .map(|mail| &mail.message_id)
                    .collect::<Vec<_>>(),
                vec![&opening.message_id, &next.message_id]
            );
            assert!(
                tree.wake_mail(&id)
                    .iter()
                    .any(|mail| mail.message_id == opening.message_id)
            );
            let mut rebuilt = tree.clone();
            rebuilt.clear_feed_views();
            let root_session = rebuilt.tree_id.clone();
            rebuilt
                .project_feed(
                    "root",
                    &root_session,
                    &[],
                    &crate::hosted::agent_tree::TreeFeedReads::default(),
                )
                .unwrap();
            replay_feed.apply(&mut rebuilt, &id).unwrap();
            rebuilt.fold_due(&id).unwrap();
            rebuilt.fold_due(&id).unwrap();
            assert_eq!(
                rebuilt.node(&id).unwrap().attempt_id,
                tree.node(&id).unwrap().attempt_id
            );
            assert_eq!(rebuilt.pending_mail(&id), tree.pending_mail(&id));
            assert_eq!(rebuilt.wake_mail(&id), tree.wake_mail(&id));
        })
        .unwrap();
}

/// Clears the reopen-window hook even when the test panics mid-delivery.
struct ReopenSlotHook(String);

impl Drop for ReopenSlotHook {
    fn drop(&mut self) {
        crate::hosted::agent::park::hooks::clear_around_reopen_spawned_child(&self.0);
    }
}

/// A mail Start whose live check sees a vacant slot, and whose slot is taken
/// after `reopen_spawned_child` returns and before `reserve_startup_admitted`,
/// answers `SlotBusy` and does not fault the child.
#[tokio::test]
async fn a_start_whose_slot_is_taken_during_reopen_answers_slot_busy() {
    let fixture = Fixture::new("slot-taken-during-reopen");
    let mut roster = crate::hosted::orchestration::RosterInput::test_working_set("selected-tuple");
    let review = crate::orchestration::protocol::TemplateName::parse("review").unwrap();
    roster.templates.get_mut(&review).unwrap().account = "codex".into();
    roster.bind_hints = crate::hosted::orchestration::BindHints::from_names(
        &[
            crate::hosted::orchestration::RosterInput::TEST_ACCOUNT,
            "codex",
        ],
        &[],
    );
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.install_snapshot(crate::hosted::orchestration::OrchestrationSnapshot::freeze(
                roster,
            ));
            Ok(())
        })
        .await
        .unwrap();
    let id = fixture.spawn();
    let sessions = fixture.sessions();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created child session required");
    };
    let locator = session.release().await.unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (id, locator) = (id.clone(), locator);
            move |tree| {
                tree.bind_session_locator(&id, locator.to_string())
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let held = Arc::new(Mutex::new(
        None::<crate::hosted::topology_runtime::ChildStartup>,
    ));
    let (runtime, child, slot) = (Arc::clone(&fixture.runtime), id.clone(), Arc::clone(&held));
    let _clear = ReopenSlotHook(id.clone());
    crate::hosted::agent::park::hooks::set_around_reopen_spawned_child(
        &id,
        Arc::new(move || {
            let (runtime, child, slot) = (Arc::clone(&runtime), child.clone(), Arc::clone(&slot));
            Box::pin(async move {
                if let Ok(startup) = runtime.reserve_startup(&child).await {
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(startup);
                }
            })
        }),
    );
    let path = fixture
        .runtime
        .read(|tree| tree.node(&id).unwrap().path.display().to_string())
        .unwrap();
    let deliverer = crate::hosted::agent::children::ProductMailDeliverer {
        parent: fixture.parent.clone(),
        runtime: Arc::clone(&fixture.runtime),
    };
    let outcome = crate::hosted::agent::children::ProductMailDeliverer::deliver(
        &deliverer,
        crate::hosted::agent_tree_tools::MailDeliveryRequest {
            agent_id: id.clone(),
            session_locator: locator.to_string(),
            disposition: crate::hosted::agent_tree::MailDisposition::Started,
            message_id: "m-during-reopen".into(),
            body: "use the v2 schema".into(),
            description: String::new(),
            prompt: String::new(),
            output_schema_json: String::new(),
            path,
            turn_token: 1,
        },
    )
    .await;
    let (fault, status) = fixture
        .runtime
        .read(|tree| {
            (
                tree.fault_reason(&id).map(str::to_owned),
                tree.node(&id).unwrap().status,
            )
        })
        .unwrap();
    assert!(
        held.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some(),
        "the other start did not take the slot during reopen"
    );
    assert_eq!(
        outcome.map(|ack| ack.turn_id),
        Err(crate::hosted::agent_tree_tools::MailDeliveryFailure::SlotBusy)
    );
    assert_eq!(fault, None, "the slot taken during reopen faulted the node");
    assert_ne!(status, NodeStatus::RecoveryRequired);
}

/// An interrupted child whose attempt still binds a turn its quiescent
/// session no longer runs, with no live slot: what a turn waiter leaves
/// before it releases the cancelled turn, or forever once no waiter is left.
async fn interrupted_child_with_an_ended_bound_turn(fixture: &Fixture) -> (String, SessionLocator) {
    let id = fixture.spawn();
    let CreateSessionOutcome::Created { session, .. } = fixture
        .sessions()
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &id).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created child session required");
    };
    let locator = session.release().await.unwrap();
    fixture.bind_turn(
        &id,
        &locator,
        "00000000-0000-0000-0000-0000000000a1"
            .parse::<plakous::model::TurnId>()
            .unwrap(),
    );
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.interrupt_agent(
                    "root",
                    &crate::orchestration::protocol::AttemptScopedRequest {
                        agent_id: id.clone(),
                        expected_attempt_id: None,
                    },
                    None,
                )
                .map(|_| ())
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
    (id, locator)
}

async fn deliver_queued(
    fixture: &Fixture,
    id: &str,
    locator: &SessionLocator,
) -> Result<
    crate::hosted::agent_tree_tools::MailDeliveryAck,
    crate::hosted::agent_tree_tools::MailDeliveryFailure,
> {
    let path = fixture
        .runtime
        .read(|tree| tree.node(id).unwrap().path.display().to_string())
        .unwrap();
    let deliverer = crate::hosted::agent::children::ProductMailDeliverer {
        parent: fixture.parent.clone(),
        runtime: Arc::clone(&fixture.runtime),
    };
    crate::hosted::agent::children::ProductMailDeliverer::deliver(
        &deliverer,
        crate::hosted::agent_tree_tools::MailDeliveryRequest {
            agent_id: id.to_owned(),
            session_locator: locator.to_string(),
            disposition: crate::hosted::agent_tree::MailDisposition::Queued,
            message_id: "m-after-unwind".into(),
            body: "use the v2 schema".into(),
            description: String::new(),
            prompt: String::new(),
            output_schema_json: String::new(),
            path,
            turn_token: 1,
        },
    )
    .await
}

/// Mail to an interrupted child whose bound turn no turn waiter watches
/// fails closed at once (`operation_recovery_required`, the child
/// `recovery_required`) instead of waiting out the send's 60 s budget for a
/// release nobody will make (spec 03 section 9).
#[tokio::test]
async fn mail_to_an_interrupted_turn_no_waiter_watches_fails_closed_at_once() {
    let fixture = Fixture::new("unwatched-interrupted-turn");
    let (id, _) = interrupted_child_with_an_ended_bound_turn(&fixture).await;
    let (sent, receipt) = fixture
        .invoke(
            "send_agent_message",
            json!({ "agent_id": id, "message": "use the v2 schema" }),
        )
        .await;
    assert!(!sent, "{receipt}");
    assert_eq!(code(&receipt), "operation_recovery_required", "{receipt}");
    assert_eq!(fixture.status(&id), NodeStatus::RecoveryRequired);
}

/// The delivery under that send: no waiter, so `RecoveryRequired`, not the
/// `TurnEnded` that makes the send wait for an unwind.
#[tokio::test]
async fn an_interrupted_turn_no_waiter_watches_is_recovery_required() {
    let fixture = Fixture::new("unwatched-interrupted-delivery");
    let (id, locator) = interrupted_child_with_an_ended_bound_turn(&fixture).await;
    let outcome = deliver_queued(&fixture, &id, &locator).await;
    assert!(
        matches!(
            outcome,
            Err(crate::hosted::agent_tree_tools::MailDeliveryFailure::RecoveryRequired(_))
        ),
        "{outcome:?}"
    );
}

/// While its turn waiter still runs, the same delivery answers `TurnEnded`:
/// the waiter releases the cancelled turn, and the send resumes the child
/// with its mail once it has.
#[tokio::test]
async fn an_interrupted_turn_its_waiter_still_watches_waits_for_the_release() {
    let fixture = Fixture::new("watched-interrupted-delivery");
    let (id, locator) = interrupted_child_with_an_ended_bound_turn(&fixture).await;
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.enter_turn_waiter(&id);
                Ok(())
            }
        })
        .await
        .unwrap();
    let outcome = deliver_queued(&fixture, &id, &locator).await;
    assert_eq!(
        outcome.map(|ack| ack.turn_id),
        Err(crate::hosted::agent_tree_tools::MailDeliveryFailure::TurnEnded)
    );
    assert_eq!(fixture.status(&id), NodeStatus::Interrupted);
}

/// Spec 03 §14.3: a child behind its feed's retention seeds its session
/// locator from the head of its branch the behind-retention page named; a
/// head of another branch, or the root, is left.
#[test]
fn a_child_behind_retention_seeds_its_locator_from_its_branch_head() {
    use crate::hosted::agent_tree::ProductAgentTree;
    use crate::orchestration::protocol::{SpawnAgentRequest, WriterMode};
    let locator = |branch: u32, checkpoint: u32| -> SessionLocator {
        format!(
            "00000000-0000-4000-8000-0000000000c1/00000000-0000-4000-8000-{branch:012x}/\
             00000000-0000-4000-8000-{checkpoint:012x}"
        )
        .parse()
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        "00000000-0000-4000-8000-0000000000aa",
        "root",
        "owner",
        dir.path().to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.bind_session_locator(&child, locator(1, 1).to_string())
        .unwrap();
    let feed = TreeFeed {
        session_id: locator(1, 1).session_id().to_string(),
        retained_from: 30,
        below_retained: Some(40),
        heads: vec![locator(2, 9), locator(1, 7)],
        head_turns: std::collections::BTreeMap::from([(
            locator(1, 7),
            Some("00000000-0000-4000-8000-000000000077".parse().unwrap()),
        )]),
        records: Vec::new(),
        reads: crate::hosted::agent_tree::TreeFeedReads::default(),
    };
    assert!(feed.went_behind_retention());
    feed.apply(&mut tree, &child).unwrap();
    assert_eq!(
        tree.node(&child).unwrap().session_locator.as_deref(),
        Some(locator(1, 7).to_string().as_str())
    );
    assert_eq!(tree.feed_cursor(&feed.session_id), 40);
    assert_eq!(
        tree.attempt(&child).unwrap().turn_id.as_deref(),
        Some("00000000-0000-4000-8000-000000000077")
    );
    assert!(tree.node(&child).unwrap().active_turn);
    assert_eq!(tree.attempt(&child).unwrap().usage.turns, 0);
    let bound = tree.attempt(&child).unwrap().clone();
    feed.apply(&mut tree, &child).unwrap();
    assert_eq!(tree.attempt(&child).unwrap(), &bound);
    let mut quiescent = feed;
    // A later retention boundary supplies a new seed, not a rewrite of
    // already-folded head evidence at the old position.
    quiescent.retained_from = 42;
    quiescent.below_retained = Some(41);
    quiescent.heads = vec![locator(1, 8)];
    quiescent.head_turns = std::collections::BTreeMap::from([(locator(1, 8), None)]);
    quiescent.apply(&mut tree, &child).unwrap();
    assert!(!tree.node(&child).unwrap().active_turn);
    assert!(tree.attempt(&child).unwrap().turn_id.is_none());
    let root_locator = tree.node("root").unwrap().session_locator.clone();
    quiescent.apply(&mut tree, "root").unwrap();
    assert_eq!(tree.node("root").unwrap().session_locator, root_locator);
}

#[tokio::test]
async fn refold_reread_spans_more_than_sixty_four_synthetic_pages() {
    use plakous::sessions::feed::{FeedPage, FeedRecord, FeedSeq, MAX_FEED_PAGE_RECORDS};
    let session = "00000000-0000-4000-8000-0000000000f6".parse().unwrap();
    let count = 65 * MAX_FEED_PAGE_RECORDS + 1;
    let records: Vec<_> = (1..=count).map(|seq| {
        let header = serde_json::from_value(json!({
            "session_id": session, "seq": seq,
            "branch_id": "00000000-0000-4000-8000-00000000000b",
            "committed_at_ms": seq,
            "change": {"created": {"genesis": "00000000-0000-4000-8000-000000003001", "revision": seq, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
        })).unwrap();
        FeedRecord::from_store(header, Vec::new())
    }).collect();
    let feed = read_tree_feed_pages(session, 0, |after| {
        let page = FeedPage::Records {
            records: records
                .iter()
                .skip(usize::try_from(after).unwrap_or(usize::MAX))
                .take(MAX_FEED_PAGE_RECORDS)
                .cloned()
                .collect(),
            retained_from: FeedSeq::new(1),
            tail: FeedSeq::new(count as u64),
        };
        std::future::ready(Ok::<_, String>(page))
    })
    .await
    .unwrap();
    assert_eq!(
        feed.records.last().unwrap().header().seq.get(),
        count as u64
    );
    let fixture = Fixture::new(&session.to_string());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (count, feed) = (count, feed.clone());
            move |tree| {
                let root = tree.root_agent_id.clone();
                let projection = feed.apply(tree, &root).unwrap();
                assert_eq!(projection.cursor, count as u64);
                Ok(())
            }
        })
        .await
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn refold_reread_refuses_a_short_run_at_the_record_cap() {
    use plakous::sessions::feed::{
        FeedPage, FeedRecord, FeedSeq, MAX_FEED_PAGE_RECORDS, MAX_FEED_RECORDS_PER_SESSION,
    };
    let session = "00000000-0000-4000-8000-0000000000f6".parse().unwrap();
    let target = MAX_FEED_RECORDS_PER_SESSION + 1;
    let feed = read_tree_feed_pages(session, 0, |after| {
        let records = ((after + 1)..=target)
            .take(MAX_FEED_PAGE_RECORDS)
            .map(|seq| {
                let header = serde_json::from_value(json!({
                    "session_id": session, "seq": seq,
                    "branch_id": "00000000-0000-4000-8000-00000000000b",
                    "committed_at_ms": seq,
                    "change": {"created": {"genesis": "00000000-0000-4000-8000-000000003001", "revision": seq, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
                })).unwrap();
                FeedRecord::from_store(header, Vec::new())
            })
            .collect();
        std::future::ready(Ok::<_, String>(FeedPage::Records {
            records,
            retained_from: FeedSeq::new(1),
            tail: FeedSeq::new(target),
        }))
    })
    .await;
    assert!(
        feed.err()
            .unwrap()
            .contains("did not reach its initial tail")
    );
}

#[tokio::test]
async fn cursor_read_only_pages_new_records_of_a_ten_thousand_record_feed() {
    use plakous::sessions::feed::{FeedPage, FeedRecord, FeedSeq, MAX_FEED_PAGE_RECORDS};
    let session: plakous::model::SessionId =
        "00000000-0000-4000-8000-0000000000f6".parse().unwrap();
    let cursor = 10_000;
    let fixture = Fixture::new(&session.to_string());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (cursor, session) = (cursor, session);
            move |tree| {
                tree.seed_feed_cursor(&session.to_string(), cursor);
                Ok(())
            }
        })
        .await
        .unwrap();
    let cursor = fixture
        .runtime
        .read(|tree| tree.feed_cursor(&session.to_string()))
        .unwrap();
    let target = cursor + 3;
    let mut requested = Vec::new();
    let feed = read_tree_feed_pages(session, cursor, |after| {
        requested.push(after);
        let records = ((after + 1)..=target)
            .take(MAX_FEED_PAGE_RECORDS)
            .map(|seq| {
                let header = serde_json::from_value(json!({
                    "session_id": session, "seq": seq,
                    "branch_id": "00000000-0000-4000-8000-00000000000b",
                    "committed_at_ms": seq,
                    "change": {"created": {"genesis": "00000000-0000-4000-8000-000000003001", "revision": seq, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
                })).unwrap();
                FeedRecord::from_store(header, Vec::new())
            }).collect();
        std::future::ready(Ok::<_, String>(FeedPage::Records {
            records, retained_from: FeedSeq::new(1), tail: FeedSeq::new(target),
        }))
    }).await.unwrap();
    assert_eq!(requested, [cursor]);
    assert_eq!(feed.records.len(), 3);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

async fn navigator_notes(
    fixture: &Fixture,
    action: crate::hosted::surface_protocol::UserAction<
        crate::hosted::runtime::test_kit::TestExtension,
    >,
) -> Vec<String> {
    use crate::hosted::runtime::test_kit::TestExtension;
    use crate::hosted::surface_protocol::HostEvent;
    use plakous_host_protocol::views::transcript::TranscriptRow;
    let rows = crate::hosted::runtime::test_kit::MemoryRows::new();
    let mut session =
        crate::hosted::sessions::SessionRecord::new(fixture.root.path().to_path_buf());
    session.id = fixture.tree_id.clone();
    let (wire, receiver) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let events = crate::hosted::runtime::Sender::over(wire);
    crate::hosted::topology_navigator::dispatch_topology_navigator_action(
        &rows,
        &session,
        &events,
        &crate::hosted::jobs::JobRegistry::default(),
        &action,
    )
    .await;
    let mut notes = Vec::new();
    for _ in 0..80 {
        for event in receiver.try_iter() {
            match event {
                HostEvent::Row(TranscriptRow::Notice(row)) => notes.push(row.text),
                HostEvent::TopologyNavigatorSnapshot(_) => notes.push("snapshot".into()),
                _ => {}
            }
        }
        let saw_note = notes.iter().any(|note| note != "snapshot");
        let saw_snapshot = notes.iter().any(|note| note == "snapshot");
        if saw_note && (saw_snapshot || notes.iter().any(|note| note.contains("different tree"))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    notes
}

fn recover_action(
    fixture: &Fixture,
    revision: u64,
    agent_id: &str,
    attempt: &str,
) -> crate::hosted::surface_protocol::UserAction<crate::hosted::runtime::test_kit::TestExtension> {
    crate::hosted::surface_protocol::UserAction::RecoverTopologyNode {
        tree_id: fixture.tree_id.clone(),
        revision,
        agent_id: agent_id.to_owned(),
        expected_attempt_id: attempt.to_owned(),
    }
}

fn tree_revision(fixture: &Fixture) -> u64 {
    fixture.runtime.read(|tree| tree.revision).unwrap()
}

fn attempt_of(fixture: &Fixture, id: &str) -> String {
    fixture
        .runtime
        .read(|tree| {
            tree.node(id)
                .unwrap()
                .attempt_id
                .as_ref()
                .unwrap()
                .as_str()
                .to_owned()
        })
        .unwrap()
}

/// `RecoverTopologyNode` against the process hub: each refusal, then one settle.
#[tokio::test]
async fn operator_recover_dispatch_refuses_what_the_host_will_not_settle() {
    let fixture = Fixture::new("nav-recover-refuse");
    let id = fixture.spawn();
    let attempt = attempt_of(&fixture, &id);
    let revision = tree_revision(&fixture);

    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, tree_revision(&fixture), "root", &attempt),
    )
    .await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("the root is not recovered from the agent list")),
        "{notes:?}"
    );

    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, tree_revision(&fixture), &id, &attempt),
    )
    .await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("this agent is not waiting on recovery")),
        "{notes:?}"
    );

    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, revision.saturating_add(9), &id, &attempt),
    )
    .await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("stale tree revision")),
        "{notes:?}"
    );
    assert!(notes.iter().any(|note| note == "snapshot"), "{notes:?}");

    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "child turn outcome is unknown".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, tree_revision(&fixture), &id, "not-the-attempt"),
    )
    .await;
    assert!(
        notes.iter().any(|note| note.contains("attempt mismatch")),
        "{notes:?}"
    );

    let mut wrong = recover_action(&fixture, tree_revision(&fixture), &id, &attempt);
    if let crate::hosted::surface_protocol::UserAction::RecoverTopologyNode { tree_id, .. } =
        &mut wrong
    {
        *tree_id = "other-tree".into();
    }
    let notes = navigator_notes(&fixture, wrong).await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("this session has a different tree")),
        "{notes:?}"
    );
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn operator_recover_dispatch_settles_and_names_the_child() {
    let fixture = Fixture::new("nav-recover-ok");
    let id = fixture.stuck_child().await;
    let attempt = attempt_of(&fixture, &id);
    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, tree_revision(&fixture), &id, &attempt),
    )
    .await;
    assert!(
        notes.iter().any(|note| note.starts_with("recovered #")),
        "{notes:?}"
    );
    assert!(notes.iter().any(|note| note == "snapshot"), "{notes:?}");
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

#[tokio::test]
async fn operator_recover_dispatch_refuses_a_held_lease_after_the_wait() {
    let fixture = Fixture::new("nav-recover-lease");
    let id = fixture.spawn();
    let holder = fixture.sessions();
    let (held, handle, _) = fixture.start_failing_turn(&holder, &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    fixture.bind_turn(&id, &held.locator(), handle.turn_id());
    fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_turn_failure(
                    &id,
                    crate::hosted::agent_tree::turn_outcome::FailedTurnDisposition::RecoveryRequired,
                    "child turn outcome is unknown".into(),
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    test_lease_wait::set(Duration::from_millis(200));
    let attempt = attempt_of(&fixture, &id);
    let notes = navigator_notes(
        &fixture,
        recover_action(&fixture, tree_revision(&fixture), &id, &attempt),
    )
    .await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("recovery_lease_held")),
        "{notes:?}"
    );
    held.release().await.unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// The reopen law owes a `recover_node` to a child with a bound turn. Mail
/// for it before that runs starts nothing: the send waits, nothing
/// dispatches, and the mail stays durable. The exact open closed the lost
/// turn, so `recover_node` marks the child owner-lost (the marked bound
/// case); the waiting send then settles.
#[tokio::test]
async fn mail_before_recover_node_waits_and_the_marked_child_then_takes_it() {
    let fixture = Fixture::new("owed-mail");
    // A native account, so the product composes the mail's Start.
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.pin_bind_hints_for_test(crate::hosted::orchestration::BindHints::from_names(
                &["claude"],
                &[],
            ));
            tree.pin_template(
                "review",
                crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model"),
            );
            Ok(())
        })
        .await
        .unwrap();
    let id = fixture.spawn();
    // The lost owner's turn: started, bound, and closed with an unknown
    // outcome when its session was released.
    let holder = fixture.sessions();
    let (held, handle, _) = fixture.start_failing_turn(&holder, &id).await;
    Fixture::await_unknown_outcome(&handle).await;
    fixture.bind_turn(&id, &held.locator(), handle.turn_id());
    held.release().await.unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.apply_reopen_law();
            Ok(())
        })
        .await
        .unwrap();
    let owed = |fixture: &Fixture| {
        fixture
            .runtime
            .read(|tree| tree.recovery_owed(&id))
            .unwrap()
    };
    assert!(owed(&fixture), "a bound turn is owed a recover_node");
    let dispatched = fixture.dispatches();
    let send = tokio::spawn({
        let (tree_id, id) = (fixture.tree_id.clone(), id.clone());
        async move {
            crate::hosted::agent::invoke_topology_tool_on_hub(
                &tree_id,
                None,
                "send_agent_message",
                &json!({ "agent_id": id, "message": "while owed" }),
                "owed-mail",
            )
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !fixture.runtime.live.lock().await.contains_key(&id),
        "the mail started no turn"
    );
    assert_eq!(fixture.dispatches(), dispatched);
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.pending_mail(&id).len())
            .unwrap(),
        1,
        "the mail is durable while the child is owed"
    );

    crate::hosted::agent::recover_owed_children(&fixture.parent, &fixture.runtime).await;
    assert!(!owed(&fixture));
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
            let attempt = tree.attempt(&id).unwrap();
            assert_eq!(attempt.status, AttemptStatus::Running);
            assert_eq!(attempt.turn_id, None);
        })
        .unwrap();
    let receipt = tokio::time::timeout(Duration::from_secs(30), send)
        .await
        .expect("the send settles once recover_node ran")
        .unwrap();
    assert!(receipt.succeeded, "{}", receipt.detail);
    let delivery: serde_json::Value = serde_json::from_str(&receipt.detail).unwrap();
    assert_eq!(delivery["disposition"], "started", "{delivery}");
}

/// A child whose recorded lease fence its `recover_node` marked owner-lost.
async fn owner_lost_child(fixture: &Fixture) -> String {
    // A native account, so the product composes the child's Starts.
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.pin_bind_hints_for_test(crate::hosted::orchestration::BindHints::from_names(
                &["claude"],
                &[],
            ));
            tree.pin_template(
                "review",
                crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model"),
            );
            Ok(())
        })
        .await
        .unwrap();
    let id = fixture.spawn();
    bind_recorded_lease_fence(fixture, &id).await;
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.apply_reopen_law();
            Ok(())
        })
        .await
        .unwrap();
    crate::hosted::agent::recover_owed_children(&fixture.parent, &fixture.runtime).await;
    let held = fixture
        .runtime
        .read(|tree| tree.loss_continuation(&id))
        .unwrap()
        .expect("the owner-lost child holds its continuation");
    assert_eq!(
        held.state,
        crate::hosted::agent_tree::LossContinuationState::Held
    );
    id
}

fn continuation_decisions(fixture: &Fixture) -> usize {
    fixture
        .runtime
        .read(|tree| {
            tree.operations()
                .values()
                .filter(|row| row.tool_name == crate::hosted::agent_tree::ContinuationIntent::KIND)
                .count()
        })
        .unwrap()
}

/// The commands submitted under a continuation identity, with their facts.
fn continuation_commands(
    fixture: &Fixture,
) -> Vec<(String, Option<crate::hosted::agent_tree::CommandFact>)> {
    fixture
        .runtime
        .read(|tree| {
            tree.commands()
                .values()
                .filter(|command| {
                    command
                        .command_id
                        .starts_with(ProductAgentTree::LOSS_RESUME_COMMAND_PREFIX)
                })
                .map(|command| (command.command_id.clone(), command.fact))
                .collect()
        })
        .unwrap()
}

/// Waits until the one continuation command the runtime admitted carries
/// its fact.
async fn continuation_admitted(fixture: &Fixture) -> String {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let [(command, Some(_))] = continuation_commands(fixture).as_slice() {
                return command.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the continuation turn is admitted")
}

#[tokio::test]
async fn placement_hold_owner_loss_keeps_consent_pending_and_stop_suppresses_reopen() {
    for stop in [false, true] {
        let fixture = Fixture::new(if stop {
            "placement-loss-stop"
        } else {
            "placement-loss-consent"
        });
        let id = owner_lost_child(&fixture).await;
        let path = fixture
            .runtime
            .read(|tree| tree.node(&id).unwrap().path.clone())
            .unwrap();
        fixture.vcs.set_placement_ready(path.clone(), false);
        let before = fixture
            .runtime
            .read(|tree| tree.attempt(&id).unwrap().usage.turns)
            .unwrap();
        let resumed =
            crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
                .await
                .unwrap();
        assert!(matches!(
            resumed.as_slice(),
            [(_, crate::hosted::agent::children::LossResume::Deferred(_))]
        ));
        assert_eq!(
            continuation_decisions(&fixture),
            1,
            "operator consent must survive unavailable placement"
        );
        assert_eq!(continuation_commands(&fixture).len(), 0);
        assert_eq!(
            fixture
                .runtime
                .read(|tree| tree.attempt(&id).unwrap().usage.turns)
                .unwrap(),
            before
        );
        if stop {
            let target = id.clone();
            fixture
                .runtime
                .mutate_then_emit(false, move |tree| {
                    tree.interrupt_agent(
                        "root",
                        &crate::orchestration::protocol::AttemptScopedRequest {
                            agent_id: target,
                            expected_attempt_id: None,
                        },
                        None,
                    )
                    .map(|_| ())
                    .map_err(|error| error.message)
                })
                .await
                .unwrap();
        }
        fixture.vcs.set_placement_ready(path, true);
        recover_tree(&fixture.tree_id).await;
        if stop {
            assert!(
                continuation_commands(&fixture).is_empty(),
                "Stop cannot be resumed by Ready"
            );
        } else {
            continuation_admitted(&fixture).await;
            recover_tree(&fixture.tree_id).await;
            assert_eq!(continuation_commands(&fixture).len(), 1);
            assert_eq!(continuation_decisions(&fixture), 1);
        }
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    }
}

/// Under the default hold the operator's Resume records the one durable
/// decision before it starts one new instruction turn; a second Resume
/// records nothing and submits nothing again.
#[tokio::test]
async fn a_held_continuation_resumes_once_with_consent_recorded_first() {
    let fixture = Fixture::new("held-resume");
    let id = owner_lost_child(&fixture).await;
    assert_eq!(continuation_decisions(&fixture), 0);
    assert_eq!(continuation_commands(&fixture), []);
    let resumed =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert_eq!(
        resumed,
        vec![(
            id.clone(),
            crate::hosted::agent::children::LossResume::Started
        )]
    );
    assert_eq!(continuation_decisions(&fixture), 1);
    let stored = ProductAgentTree::reopen(
        fixture
            .store
            .load(&fixture.tree_id)
            .unwrap()
            .expect("the tree is stored"),
    );
    assert_eq!(
        stored
            .operations()
            .values()
            .filter(|row| row.tool_name == crate::hosted::agent_tree::ContinuationIntent::KIND)
            .count(),
        1,
        "consent is durable"
    );
    let command = continuation_admitted(&fixture).await;
    let again =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert_ne!(
        again[0].1,
        crate::hosted::agent::children::LossResume::Started,
        "{again:?}"
    );
    assert_eq!(continuation_decisions(&fixture), 1);
    assert_eq!(
        continuation_commands(&fixture)
            .into_iter()
            .map(|(command, _)| command)
            .collect::<Vec<_>>(),
        [command]
    );
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// The crash window between consent and dispatch: a recorded decision whose
/// turn was never submitted is pending, and the next recovery run submits
/// it once under its own command id, even under hold.
#[tokio::test]
async fn a_recorded_continuation_is_submitted_once_by_the_next_run() {
    let fixture = Fixture::new("pending-resume");
    let id = owner_lost_child(&fixture).await;
    let recorded = fixture
        .runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            move |tree| {
                tree.record_loss_continuation(&id, 1)
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();
    assert!(!fixture.runtime.continues_after_loss());
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_admitted(&fixture).await, recorded);
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_decisions(&fixture), 1);
    assert_eq!(continuation_commands(&fixture).len(), 1);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// Under `resume_after_loss = "continue"` the recovery run resumes a held
/// child once by itself; under hold it leaves it held.
#[tokio::test]
async fn a_continue_policy_resumes_a_held_child_once() {
    let fixture = Fixture::new("continue-resume");
    let id = owner_lost_child(&fixture).await;
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_decisions(&fixture), 0, "hold leaves it held");
    assert_eq!(
        fixture
            .runtime
            .read(|tree| tree.loss_continuation(&id).map(|held| held.state))
            .unwrap(),
        Some(crate::hosted::agent_tree::LossContinuationState::Held)
    );
    fixture.runtime.set_continue_after_loss(true);
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_decisions(&fixture), 1);
    continuation_admitted(&fixture).await;
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_decisions(&fixture), 1);
    assert_eq!(continuation_commands(&fixture).len(), 1);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

fn interrupt_hook(fixture: &Fixture, id: &str) -> crate::hosted::agent::park::hooks::Hook {
    let (runtime, target) = (fixture.runtime.clone(), id.to_owned());
    Arc::new(move || {
        let (runtime, target) = (runtime.clone(), target.clone());
        Box::pin(async move {
            runtime
                .mutate_then_emit(false, move |tree| {
                    tree.interrupt_agent(
                        "root",
                        &crate::orchestration::protocol::AttemptScopedRequest {
                            agent_id: target,
                            expected_attempt_id: None,
                        },
                        None,
                    )
                    .map(|_| ())
                    .map_err(|error| error.message)
                })
                .await
                .unwrap();
        })
    })
}

/// Prepares the continuation's command the way a Start does before it
/// submits, as a crash between preparation and submission leaves it.
async fn prepare_continuation(fixture: &Fixture, id: &str) -> String {
    prepare_continuation_with_text(
        fixture,
        id,
        crate::hosted::child_prompts::PLAK_CHILD_LOSS_RESUME_TEMPLATE,
    )
    .await
}

async fn prepare_continuation_with_text(fixture: &Fixture, id: &str, text: &'static str) -> String {
    let id = id.to_owned();
    fixture
        .runtime
        .mutate_then_emit(false, move |tree| {
            let command = tree
                .record_loss_continuation(&id, 1)
                .map_err(|error| error.message)?;
            let attempt = tree
                .node(&id)
                .map_err(|error| error.message)?
                .attempt_id
                .clone();
            tree.record_command(crate::hosted::agent_tree::AgentCommand::intent(
                command.clone(),
                &id,
                attempt,
                crate::hosted::agent_tree::AgentCommandKind::Resume,
                text,
                Vec::new(),
            ))
            .map_err(|error| error.message)?;
            Ok(command)
        })
        .await
        .unwrap()
}

/// An interrupt that lands after consent and before the Start reserves the
/// child ends the continuation there: nothing is submitted and the child
/// stays interrupted.
#[tokio::test]
async fn an_interrupt_after_consent_and_before_reserve_starts_nothing() {
    let fixture = Fixture::new("resume-before-reserve");
    let id = owner_lost_child(&fixture).await;
    let dispatched = fixture.dispatches();
    crate::hosted::agent::park::hooks::set_before_loss_continuation_reserve(
        &id,
        interrupt_hook(&fixture, &id),
    );
    let resumed =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert_eq!(
        resumed,
        vec![(
            id.clone(),
            crate::hosted::agent::children::LossResume::NotHeld
        )]
    );
    assert_eq!(continuation_decisions(&fixture), 1, "consent came first");
    assert!(
        continuation_commands(&fixture)
            .iter()
            .all(|(_, fact)| fact.is_some()),
        "no continuation command is left unresolved"
    );
    assert_eq!(fixture.dispatches(), dispatched);
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
            assert_eq!(tree.attempt(&id).unwrap().turn_id, None);
            assert_eq!(tree.loss_continuation(&id), None);
        })
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// An interrupt that lands after the runtime admitted the continuation and
/// before its turn binds refuses the bind: no turn is bound and the
/// command is settled from its record.
#[tokio::test]
async fn an_interrupt_after_admission_and_before_bind_binds_nothing() {
    let fixture = Fixture::new("resume-before-bind");
    let id = owner_lost_child(&fixture).await;
    crate::hosted::agent::park::hooks::set_after_loss_continuation_admission(
        &id,
        interrupt_hook(&fixture, &id),
    );
    let resumed =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [(agent, crate::hosted::agent::children::LossResume::Ended(_))] if agent == &id
        ),
        "{resumed:?}"
    );
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
            assert_eq!(tree.attempt(&id).unwrap().turn_id, None, "no turn bound");
            assert_eq!(tree.loss_continuation(&id), None);
        })
        .unwrap();
    let commands = continuation_commands(&fixture);
    assert_eq!(commands.len(), 1);
    assert!(
        commands[0].1.is_some(),
        "the command is settled: {commands:?}"
    );
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// The same window when the admitted turn reaches its provider before the
/// release stops it, as load allows: the turn ends needing recovery, which
/// a terminal fold leaves bound, and still no turn is bound.
#[tokio::test]
async fn an_interrupt_before_bind_binds_nothing_after_the_admitted_turn_dispatched() {
    let fixture = Fixture::new("resume-dispatched-before-bind");
    let id = owner_lost_child(&fixture).await;
    let interrupt = interrupt_hook(&fixture, &id);
    let (runtime, sessions, target) = (fixture.runtime.clone(), fixture.sessions(), id.clone());
    crate::hosted::agent::park::hooks::set_after_loss_continuation_admission(
        &id,
        Arc::new(move || {
            let (interrupt, runtime, sessions, target) = (
                interrupt.clone(),
                runtime.clone(),
                Arc::clone(&sessions),
                target.clone(),
            );
            Box::pin(async move {
                interrupt().await;
                let outcome = continuation_ended_in_feed(&runtime, &sessions, &target).await;
                assert_eq!(
                    outcome,
                    plakous::sessions::feed::FeedTurnOutcome::RecoveryRequired
                );
            })
        }),
    );
    let resumed =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [(agent, crate::hosted::agent::children::LossResume::Ended(reason))]
                if agent == &id
                    && reason.ends_with(crate::hosted::agent::children::ADMITTED_TURN_REACHED_PROVIDER)
        ),
        "the note says the turn reached its provider: {resumed:?}"
    );
    fixture
        .runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
            assert_eq!(tree.attempt(&id).unwrap().turn_id, None, "no turn bound");
            assert_eq!(tree.loss_continuation(&id), None);
        })
        .unwrap();
    let commands = continuation_commands(&fixture);
    assert_eq!(commands.len(), 1);
    assert!(
        commands[0].1.is_some(),
        "the command is settled: {commands:?}"
    );
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// A child Start whose admitted turn is cancelled before the Start binds it,
/// as an operator's stop can land, has that cancel answered and its turn
/// ended cancelled, wherever in the window the cancel lands.
#[tokio::test]
async fn a_child_start_cancelled_before_its_bind_ends_cancelled() {
    for delay_ms in [0_u64, 5, 20] {
        let fixture = Fixture::new(&format!("cancel-before-bind-{delay_ms}"));
        let id = owner_lost_child(&fixture).await;
        let (workspace, evidence) = (fixture.root.path().to_path_buf(), fixture.evidence.clone());
        let _held = fixture.binding.install(Arc::new(move |_, _, _| {
            let controller =
                BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &evidence)
                    .map_err(|error| error.to_string())?;
            let script: plakous_offline_crash_harness::script::ScriptPlan =
                serde_json::from_value(json!({
                    "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
                    "steps": [{"output": {"text": "never answered"}, "stall_ms": 120_000}],
                }))
                .map_err(|error| error.to_string())?;
            plakous_offline_crash_harness::projected_scripted_runtime_binding(
                &workspace,
                controller,
                Arc::new(script),
            )
            .map_err(|error| error.to_string())
        }));
        let settled = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&settled);
        crate::hosted::agent::park::hooks::set_after_child_admission(
            &id,
            Arc::new(move |control| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let settlement = crate::hosted::interrupt::settle_cancel(
                        control.cancel(),
                        plakous_host_protocol::limits::HOST_CANCEL_SETTLE_TIMEOUT,
                    )
                    .await;
                    *seen.lock().unwrap() = Some(settlement);
                })
            }),
        );
        let resumed =
            crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
                .await
                .unwrap();
        assert_eq!(
            *settled.lock().unwrap(),
            Some(crate::hosted::interrupt::CancelSettlement::Settled),
            "{delay_ms} ms: {resumed:?}"
        );
        let outcome = continuation_ended_in_feed(&fixture.runtime, &fixture.sessions(), &id).await;
        assert!(
            matches!(
                outcome,
                plakous::sessions::feed::FeedTurnOutcome::Cancelled { .. }
            ),
            "{delay_ms} ms: {outcome:?}"
        );
        crate::hosted::agent::park::hooks::clear_after_child_admission(&id);
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    }
}

/// Waits until the child's feed records the terminal of the turn the
/// continuation's command started, and returns its outcome.
async fn continuation_ended_in_feed(
    runtime: &ProductTopologyRuntime,
    sessions: &Arc<AgentSessions>,
    id: &str,
) -> plakous::sessions::feed::FeedTurnOutcome {
    let (locator, command) = runtime
        .read(|tree| {
            let command = tree
                .commands()
                .values()
                .find(|command| {
                    command
                        .command_id
                        .starts_with(ProductAgentTree::LOSS_RESUME_COMMAND_PREFIX)
                })
                .map(|command| command.command_id.clone());
            (tree.node(id).unwrap().session_locator.clone(), command)
        })
        .unwrap();
    let (locator, command) = (locator.unwrap(), command.unwrap());
    let session_id = locator.parse::<SessionLocator>().unwrap().session_id();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let feed = read_tree_feed(sessions, session_id, 0).await.unwrap();
            let outcome = feed
                .records
                .iter()
                .flat_map(plakous::sessions::feed::FeedRecord::facts)
                .find_map(|fact| match fact {
                    plakous::sessions::feed::FeedFact::TurnTerminal {
                        command_id,
                        outcome,
                        ..
                    } if command_id.as_str() == command => Some(*outcome),
                    _ => None,
                });
            if let Some(outcome) = outcome {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the continuation's turn ends")
}

/// An owed child's owner-lost mark withdraws what never ran but keeps a
/// still-pending continuation's command for the continuation to resubmit.
#[tokio::test]
async fn an_owed_childs_mark_keeps_its_pending_continuation() {
    const OLD_INSTRUCTION: &str = "The host running this assignment was lost, which interrupted your work: a turn in progress, or your wait between turns. Continue the same assignment from the last completed step: check what already happened before you act, and do not repeat completed actions. This is a new turn, not a replay of anything that was lost. Keep the same turn_token and result schema; call submit_result when the assignment is done.";
    let fixture = Fixture::new("mark-keeps-pending");
    let id = owner_lost_child(&fixture).await;
    let command = prepare_continuation_with_text(&fixture, &id, OLD_INSTRUCTION).await;
    // Another command the lost process prepared makes the child owed.
    let other = "plak:test:followup".to_owned();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (id, other) = (id.clone(), other.clone());
            move |tree| {
                let attempt = tree
                    .node(&id)
                    .map_err(|error| error.message)?
                    .attempt_id
                    .clone();
                tree.record_command(crate::hosted::agent_tree::AgentCommand::intent(
                    other,
                    &id,
                    attempt,
                    crate::hosted::agent_tree::AgentCommandKind::Followup,
                    "again",
                    Vec::new(),
                ))
                .map_err(|error| error.message)?;
                tree.apply_reopen_law();
                Ok(())
            }
        })
        .await
        .unwrap();
    assert!(
        fixture
            .runtime
            .read(|tree| tree.recovery_owed(&id))
            .unwrap()
    );
    crate::hosted::agent::recover_owed_children(&fixture.parent, &fixture.runtime).await;
    fixture
        .runtime
        .read(|tree| {
            assert!(
                tree.commands()[&other].withdrawn,
                "what never ran is withdrawn"
            );
            assert!(
                tree.commands()[&command].unresolved(),
                "the pending continuation's command is kept"
            );
            assert_eq!(
                tree.loss_continuation(&id).map(|held| held.state),
                Some(crate::hosted::agent_tree::LossContinuationState::Pending)
            );
        })
        .unwrap();
    recover_tree(&fixture.tree_id).await;
    assert_eq!(continuation_admitted(&fixture).await, command);
    assert_eq!(
        continuation_commands(&fixture),
        [(
            command.clone(),
            Some(crate::hosted::agent_tree::CommandFact::Accepted)
        )]
    );
    fixture
        .runtime
        .read(|tree| assert_eq!(tree.commands()[&command].text, OLD_INSTRUCTION))
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// A Wake the lost process prepared over the child's unread mail and the
/// runtime never admitted is withdrawn by the take's mark: its batch is
/// released unread and unclaimed, so the continuation, by the operator's
/// Resume under hold or by itself under `continue`, delivers the mail
/// exactly once.
#[tokio::test]
async fn a_withdrawn_wake_leaves_its_mail_for_one_continuation() {
    use crate::hosted::driver::ledger::{
        BatchRule, CommandIntent, CommandKind, CommandLedger as _,
    };
    for continues in [false, true] {
        let fixture = Fixture::new(if continues {
            "withdrawn-wake-continue"
        } else {
            "withdrawn-wake-hold"
        });
        let id = owner_lost_child(&fixture).await;
        fixture
            .runtime
            .mutate_then_emit(false, {
                let id = id.clone();
                move |tree| {
                    tree.send_agent_message(
                        "root",
                        &SendAgentMessageRequest {
                            acknowledge_recovery: None,
                            refresh: None,
                            agent_id: id,
                            message: "status?".into(),
                            purpose: None,
                            priority: None,
                            in_reply_to: None,
                            output_schema_json: None,
                        },
                        None,
                    )
                    .map(|_| ())
                    .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        let message = fixture
            .runtime
            .read(|tree| tree.wake_mail(&id)[0].message_id.clone())
            .unwrap();
        // The lost process journaled a wake over that mail; nothing admitted it.
        let wake = "plak:test:lost-wake".to_owned();
        crate::hosted::agent::ledger::ChildLedger::new(fixture.runtime.driver(), &id)
            .prepare(CommandIntent {
                command_id: &wake,
                kind: CommandKind::Wake,
                base_text: crate::hosted::child_prompts::PLAK_CHILD_WAKE_PROMPT,
                batch: BatchRule::WakeAll,
            })
            .await
            .unwrap();
        assert!(
            fixture
                .runtime
                .read(|tree| tree.commands()[&wake].message_ids.contains(&message))
                .unwrap(),
            "the wake's batch carries the mail"
        );
        fixture
            .runtime
            .mutate_then_emit(false, |tree| {
                tree.apply_reopen_law();
                Ok(())
            })
            .await
            .unwrap();
        crate::hosted::agent::recover_owed_children(&fixture.parent, &fixture.runtime).await;
        fixture
            .runtime
            .read(|tree| {
                assert!(
                    tree.commands()[&wake].withdrawn,
                    "what never ran is withdrawn"
                );
                assert_eq!(
                    tree.wake_mail(&id)
                        .iter()
                        .map(|mail| mail.message_id.clone())
                        .collect::<Vec<_>>(),
                    std::slice::from_ref(&message),
                    "the batch is released unread and unclaimed"
                );
            })
            .unwrap();
        if continues {
            fixture.runtime.set_continue_after_loss(true);
            recover_tree(&fixture.tree_id).await;
        } else {
            let resumed = crate::hosted::agent::children::operator_resume_after_loss(
                &fixture.runtime,
                Some(&id),
            )
            .await
            .unwrap();
            assert_eq!(
                resumed,
                vec![(
                    id.clone(),
                    crate::hosted::agent::children::LossResume::Started
                )]
            );
        }
        let continuation = continuation_admitted(&fixture).await;
        fixture
            .runtime
            .read(|tree| {
                let carriers = tree
                    .commands()
                    .values()
                    .filter(|command| {
                        command.message_ids.contains(&message)
                            && command.fact
                                == Some(crate::hosted::agent_tree::CommandFact::Accepted)
                    })
                    .map(|command| command.command_id.clone())
                    .collect::<Vec<_>>();
                assert_eq!(
                    carriers,
                    std::slice::from_ref(&continuation),
                    "read exactly once"
                );
                assert_eq!(
                    tree.wake_mail(&id),
                    [] as [crate::hosted::agent_tree::MailRecord; 0]
                );
            })
            .unwrap();
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    }
}

/// A continuation prepared and then ended by an interrupt strands nothing:
/// the reopen law owes the child, its recovery withdraws the command, and
/// the child takes mail again.
#[tokio::test]
async fn an_interrupted_prepared_continuation_leaves_the_child_taking_mail() {
    let fixture = Fixture::new("interrupted-prepared");
    let id = owner_lost_child(&fixture).await;
    let command = prepare_continuation(&fixture, &id).await;
    (interrupt_hook(&fixture, &id))().await;
    fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.apply_reopen_law();
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        fixture
            .runtime
            .read(|tree| tree.recovery_owed(&id))
            .unwrap()
    );
    recover_tree(&fixture.tree_id).await;
    fixture
        .runtime
        .read(|tree| {
            assert!(!tree.commands()[&command].unresolved(), "withdrawn");
            assert!(!tree.recovery_owed(&id));
            assert_eq!(tree.loss_continuation(&id), None);
        })
        .unwrap();
    let receipt = crate::hosted::agent::invoke_topology_tool_on_hub(
        &fixture.tree_id,
        None,
        "send_agent_message",
        &json!({ "agent_id": id, "message": "after the interrupt" }),
        "after-interrupt-mail",
    )
    .await
    .unwrap();
    assert!(receipt.succeeded, "{}", receipt.detail);
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// A Resume of a continuation an interrupt ended after its command was
/// prepared withdraws that command at once, with no reopen.
#[tokio::test]
async fn a_resume_of_an_ended_prepared_continuation_withdraws_its_command() {
    let fixture = Fixture::new("resume-ended-prepared");
    let id = owner_lost_child(&fixture).await;
    let command = prepare_continuation(&fixture, &id).await;
    (interrupt_hook(&fixture, &id))().await;
    let resumed =
        crate::hosted::agent::children::operator_resume_after_loss(&fixture.runtime, Some(&id))
            .await
            .unwrap();
    assert_eq!(
        resumed,
        vec![(
            id.clone(),
            crate::hosted::agent::children::LossResume::NotHeld
        )]
    );
    fixture
        .runtime
        .read(|tree| assert!(tree.commands()[&command].withdrawn, "withdrawn"))
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// Mail to a child whose prepared continuation an interrupt ended is
/// delivered in the same session: its Start withdraws the ended command
/// instead of waiting behind it for a reopen.
#[tokio::test]
async fn mail_after_an_ended_prepared_continuation_needs_no_reopen() {
    let fixture = Fixture::new("mail-ended-prepared");
    let id = owner_lost_child(&fixture).await;
    let command = prepare_continuation(&fixture, &id).await;
    (interrupt_hook(&fixture, &id))().await;
    let receipt = crate::hosted::agent::invoke_topology_tool_on_hub(
        &fixture.tree_id,
        None,
        "send_agent_message",
        &json!({ "agent_id": id, "message": "after the interrupt" }),
        "after-ended-mail",
    )
    .await
    .unwrap();
    assert!(receipt.succeeded, "{}", receipt.detail);
    fixture
        .runtime
        .read(|tree| assert!(tree.commands()[&command].withdrawn, "withdrawn"))
        .unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// What a planned handoff hands over, for the host-level handoff tests.
impl Fixture {
    /// A child whose turn is running, one parked between turns, and one
    /// parked whose attempt spent its `max_turns`, each with a session the
    /// next host can reopen.
    pub(crate) async fn handoff_children(&self) -> [String; 3] {
        self.runtime
            .mutate_then_emit(false, |tree| {
                tree.pin_bind_hints_for_test(crate::hosted::orchestration::BindHints::from_names(
                    &["claude"],
                    &[],
                ));
                tree.pin_template(
                    "review",
                    crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model"),
                );
                let mut spent =
                    crate::hosted::orchestration::RosterBinding::leaf("claude", "test-model");
                spent.max_turns = Some(1);
                tree.pin_template("spent", spent);
                Ok(())
            })
            .await
            .unwrap();
        let running = self.spawn();
        let parked = self.spawn();
        let spent = self
            .runtime
            .mutate_then_emit(false, |tree| {
                tree.spawn_agent(
                    "root",
                    &SpawnAgentRequest::test_named("spent", Tier::ReadOnly, "spent", "work"),
                    None,
                )
                .map(|spawned| spawned.agent_id)
                .map_err(|error| error.message)
            })
            .await
            .unwrap();
        let sessions = self.sessions();
        for id in [&running, &parked, &spent] {
            let (held, handle, _) = self.start_failing_turn(&sessions, id).await;
            Self::await_unknown_outcome(&handle).await;
            self.bind_turn(id, &held.locator(), handle.turn_id());
            held.release().await.unwrap();
        }
        for id in [&parked, &spent] {
            let id = id.clone();
            self.runtime
                .mutate_then_emit(false, move |tree| {
                    tree.release_attempt_turn(&id)
                        .and_then(|()| tree.park_child(&id, Vec::new()))
                        .map_err(|error| error.message)
                })
                .await
                .unwrap();
        }
        [running, parked, spent]
    }

    /// The next host's custody take: the reopen law, then one recovery run
    /// with its continuation pass. A planned handoff gave custody up at the
    /// end of its release, so the take takes it again first.
    pub(crate) async fn next_host_take(&self) {
        self.runtime.driver().retake_custody_for_test().unwrap();
        self.runtime
            .mutate_then_emit(false, |tree| {
                tree.apply_reopen_law();
                Ok(())
            })
            .await
            .unwrap();
        recover_tree(&self.tree_id).await;
    }

    /// Each child's continuation cause as the stored rows derive it, with
    /// `None` for a child that holds no continuation.
    pub(crate) fn stored_continuation_causes(
        &self,
    ) -> std::collections::BTreeMap<String, Option<crate::hosted::agent_tree::ContinuationCause>>
    {
        let Some(stored) = self.store.load(&self.tree_id).unwrap() else {
            return std::collections::BTreeMap::new();
        };
        let tree = ProductAgentTree::reopen(stored);
        tree.nodes()
            .keys()
            .filter(|id| **id != tree.root_agent_id)
            .map(|id| {
                (
                    id.clone(),
                    tree.loss_continuation(id).map(|held| held.cause),
                )
            })
            .collect()
    }

    /// Continuation decisions, and the continuation commands with their facts.
    pub(crate) fn continuations(
        &self,
    ) -> (
        usize,
        Vec<(String, Option<crate::hosted::agent_tree::CommandFact>)>,
    ) {
        (continuation_decisions(self), continuation_commands(self))
    }

    /// Waits until each continuation command carries a fact.
    pub(crate) async fn continuations_settled(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let commands = continuation_commands(self);
                if commands.len() == count && commands.iter().all(|(_, fact)| fact.is_some()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the continuations are admitted");
    }
}

/// Children stop one store reserve before the root through the product's own
/// wiring. With the shared store past the children's mark, `spawn_agent`
/// refuses `storage_low` and mints nothing, a spawn's create is refused and
/// creates nothing, a reopened child's next turn is refused, and the root's
/// next turn is admitted.
#[tokio::test]
async fn children_stop_one_reserve_before_the_root_through_the_product_wiring() {
    use std::num::NonZeroUsize;
    let fixture = Fixture::new("child-mark");
    // 128 checkpoints: the root's new work stops at 112, the children's at 96.
    let limited = Arc::new(
        AgentSessions::new(
            plakous::sessions::SessionBackend::sqlite_with_retention_bounds(
                fixture.database(),
                NonZeroUsize::new(128).unwrap(),
                NonZeroUsize::new(1 << 20).unwrap(),
                NonZeroUsize::new(1 << 30).unwrap(),
            )
            .unwrap(),
        )
        .unwrap(),
    );
    crate::hosted::agent::roots::tests::seed_runtime_sessions(
        fixture.parent.state_roots(),
        Arc::clone(&limited),
    );
    let sessions = fixture.sessions();
    let loopback = || {
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, &fixture.evidence)
                .unwrap();
        plakous_offline_crash_harness::runtime_binding(fixture.root.path(), controller).unwrap()
    };
    let create = |operation: String| {
        let sessions = Arc::clone(&sessions);
        let binding = loopback();
        async move {
            let CreateSessionOutcome::Created { session, .. } = sessions
                .create(CreateSessionRequest::new(
                    SessionOperationId::new(operation).unwrap(),
                    binding,
                ))
                .await
                .unwrap()
            else {
                panic!("created session required")
            };
            session.release().await.unwrap()
        }
    };
    let root = create("child-mark:root".into()).await;

    // A child created below the mark, through the children's handle.
    let child = fixture.spawn();
    let CreateSessionOutcome::Created { session, .. } = fixture
        .parent
        .state_roots()
        .child_runtime_sessions()
        .unwrap()
        .create(CreateSessionRequest::new(
            spawn_child_operation_id(&fixture.tree_id, &child).unwrap(),
            fixture.binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("created child session required")
    };
    let child_locator = session.release().await.unwrap();
    fixture
        .runtime
        .mutate_then_emit(false, {
            let (child, locator) = (child.clone(), child_locator.to_string());
            move |tree| {
                tree.record_child_session(&child, &locator)
                    .map_err(|error| error.message)
            }
        })
        .await
        .unwrap();

    // Fill to the children's mark through the root's handle.
    let mut fillers = 0;
    while sessions.store_usage().await.unwrap()[0].used() < 96 {
        fillers += 1;
        assert!(fillers < 128, "the store never reached the children's mark");
        create(format!("child-mark:filler-{fillers}")).await;
    }
    let used = sessions.store_usage().await.unwrap()[0].used();
    assert!(used < 100, "the root keeps headroom: {used}");

    // spawn_agent: storage_low, nothing minted. The host's poll keeps the
    // process's last reading; the test takes one.
    assert!(
        fixture
            .parent
            .state_roots()
            .read_store_fill()
            .await
            .is_some_and(|fill| fill.children_stopped())
    );
    let nodes = fixture.live_nodes();
    let (succeeded, refused) = fixture
        .invoke(
            "spawn_agent",
            json!({
                "template": "review",
                "prompt": "review the diff",
                "output_schema_json": "{\"type\":\"object\"}",
                "tier": "read_only",
            }),
        )
        .await;
    assert!(!succeeded, "{refused}");
    assert_eq!(code(&refused), "storage_low", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap_or_default()
            .contains("where child agents' new work stops"),
        "{refused}"
    );
    assert_eq!(fixture.live_nodes(), nodes, "a refused spawn minted a node");

    // A spawn's create past the mark creates nothing.
    let spawned = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let operation = spawn_child_operation_id(&fixture.tree_id, &spawned.agent_id).unwrap();
    let start = crate::hosted::agent_tree_tools::SpawnStart {
        path: fixture.root.path().display().to_string(),
        spawned,
        description: "review".into(),
        prompt: "review the diff".into(),
        output_schema_json: "{}".into(),
        turn_token: 1,
        tier: Tier::ReadOnly,
        account: "claude/frozen".into(),
        tuple_id: "claude-opus-5-5".into(),
        effort: None,
    };
    let created = crate::hosted::agent::children::create_spawned_child_session(
        &fixture.parent,
        &start,
        tokio::time::Instant::now() + Duration::from_secs(120),
    )
    .await;
    assert!(
        matches!(
            created,
            Err(crate::hosted::agent_tree_tools::SpawnBindError::Refused(_))
        ),
        "a spawn's create passed the children's mark"
    );
    assert_eq!(sessions.accepted_create(&operation).await.unwrap(), None);

    // The spawn replay (a never-accepted create) goes through the children's
    // handle too. Past the mark it is refused and creates nothing; the plain
    // handle would create it, because the root still has ordinary headroom.
    let uncreated = fixture
        .runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map(|spawned| spawned.agent_id)
                .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let replay_operation = spawn_child_operation_id(&fixture.tree_id, &uncreated).unwrap();
    let replayed = ParentSessionPort {
        parent: fixture.parent.clone(),
    }
    .replay_create(&fixture.runtime, &uncreated)
    .await;
    let Err(refusal) = replayed else {
        panic!("a spawn replay created a session past the children's mark");
    };
    assert!(
        refusal
            .error
            .message
            .contains("subordinate ordinary writes stop at 96"),
        "{}",
        refusal.error.message
    );
    assert_eq!(
        sessions.accepted_create(&replay_operation).await.unwrap(),
        None,
        "a refused spawn replay created a session"
    );

    // The reopened child's next turn is refused, typed, with nothing written.
    let path = fixture
        .runtime
        .read(|tree| tree.node(&child).unwrap().path.display().to_string())
        .unwrap();
    let ChildReopen::Attached { session, .. } = reopen_spawned_child(
        &fixture.parent,
        &child,
        &path,
        &child_locator.to_string(),
        "child-mark",
        ChildReopenMode::OWNER,
    )
    .await
    .unwrap() else {
        panic!("the child reopens");
    };
    let refused = session
        .agent()
        .unwrap()
        .command(plakous::agent::TurnCommand::Start {
            command_id: CommandId::new("child-mark:child-turn").unwrap(),
            input: "more work".to_owned().into(),
        })
        .await
        .unwrap();
    let rejection = refused
        .acknowledgement()
        .rejection()
        .expect("the child's turn was admitted past its mark");
    assert_eq!(
        rejection.kind(),
        plakous::agent::ControlErrorKind::StoragePressure
    );
    assert_eq!(sessions.store_usage().await.unwrap()[0].used(), used);
    session.release().await.unwrap();

    // The root's next turn is admitted.
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("child-mark:open-root").unwrap(),
            root,
            loopback(),
        ))
        .await
        .unwrap()
    else {
        panic!("the root reopens");
    };
    let result = session
        .agent()
        .prompt("the root keeps working")
        .await
        .unwrap()
        .result()
        .await
        .unwrap();
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    session.release().await.unwrap();
    crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
}

/// A card names a kind; a spawn resolves it through the tree's root line
/// head (spec 03 §2.1): the root kind is the head's own account, another
/// kind the head's stored choice. With no root session to read, the spawn
/// fails closed instead of binding the card's bare kind.
#[tokio::test]
async fn a_kind_card_resolves_through_the_root_line_head_or_fails_closed() {
    let fixture = Fixture::new("spawn-account-resolution");
    let refused = crate::hosted::agent::children::spawn_account(&fixture.parent, "claude")
        .await
        .unwrap_err();
    assert!(refused.contains("could not be read"), "{refused}");
    let mut head = crate::hosted::sessions::SessionRecord::new(fixture.root.path().to_path_buf());
    head.node = crate::hosted::sessions::SessionNode::genesis(&fixture.tree_id);
    head.account = Some("codex/work".into());
    head.account_choices
        .insert("claude".into(), "claude/alt".into());
    fixture
        .parent
        .state_roots()
        .session_records()
        .save(&mut head)
        .unwrap();
    let resolve =
        |card: &'static str| crate::hosted::agent::children::spawn_account(&fixture.parent, card);
    assert_eq!(resolve("claude").await.unwrap(), "claude/alt");
    assert_eq!(resolve("codex").await.unwrap(), "codex/work");
    assert_eq!(resolve("claude/frozen").await.unwrap(), "claude/frozen");
    let unset = resolve("grok").await.unwrap_err();
    assert!(unset.contains("no grok account is chosen"), "{unset}");
}
