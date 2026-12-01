//! Real child owners killed during a parked wake and an initial model turn.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "process crash fixture"
)]
use crate::hosted::runtime::test_kit::BlockOn as _;

use std::io::{BufRead, Read, Write};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::orchestration::store::SqliteTreeStore;
use plakous::agent::CommandId;
use plakous::sessions::{CreateSessionOutcome, CreateSessionRequest};
use plakous_offline_crash_harness::gate::GateHandle;
use plakous_offline_crash_harness::script::ScriptPlan;
use plakous_offline_crash_harness::{
    BoundaryController, scripted_artifact_runtime_binding, scripted_pi_runtime_binding,
};
use serde_json::json;

use crate::hosted::agent::children::{ChildTurnIdentity, spawn_child_operation_id};
use crate::hosted::agent::{
    ApiTopologyParent, AttachedCodingSession, NATIVE_RUN_MAX_MODEL_ROUNDS, ProductStateRoots,
    SpawnParent,
};
use crate::hosted::agent_tree::{ProductAgentTree, TreeStore as _};
use crate::hosted::agent_tree_protocol::{
    NodeStatus, SendAgentMessageRequest, SpawnAgentRequest, TopologyErrorCode, WriterMode,
};
use crate::hosted::binding::{CompositionSelection, ResolvedProtocol};
use crate::hosted::driver::ledger::{BatchRule, CommandIntent, CommandKind, CommandLedger};

const ROOT_ENV: &str = "PLAK_CHILD_REOPEN_FIXTURE_ROOT";
const MODE_ENV: &str = "PLAK_CHILD_REOPEN_FIXTURE_MODE";
const READY: &str = "CHILD_CUT_READY";

mod collection;

type LiveFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct CancelOnly(crate::hosted::agent::children::ProductLiveCanceller);

impl crate::hosted::agent_tree_tools::ChildController for CancelOnly {
    fn services(&self) -> crate::hosted::agent_tree_tools::ChildServices {
        crate::hosted::agent_tree_tools::ChildServices::CANCEL
    }
    fn cancel_agents(
        &self,
        ids: Vec<String>,
        signalled: tokio::sync::oneshot::Sender<()>,
    ) -> LiveFuture<
        '_,
        Result<
            crate::hosted::agent_tree_tools::LiveCancelOutcome,
            crate::hosted::agent_tree_tools::LiveCancelFailure,
        >,
    > {
        self.0.cancel_agents(ids, signalled)
    }
}

/// Holds a real runtime's release result before the hub can publish its feed.
struct UnpublishedRelease {
    inner: Box<dyn crate::hosted::topology_runtime::LiveChildHandle>,
    released: Arc<tokio::sync::Notify>,
}

impl crate::hosted::topology_runtime::LiveChildHandle for UnpublishedRelease {
    fn agent(&self) -> Option<plakous::agent::Agent> {
        self.inner.agent()
    }
    fn turn_id(&self) -> plakous::model::TurnId {
        self.inner.turn_id()
    }
    fn turn_control(&self) -> plakous::agent::TurnControl {
        self.inner.turn_control()
    }
    fn follow_up(
        &self,
        command: CommandId,
        body: String,
    ) -> LiveFuture<'static, Result<(), String>> {
        self.inner.follow_up(command, body)
    }
    fn follow_up_barrier(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        self.inner.follow_up_barrier()
    }
    fn restart(
        &mut self,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        command: CommandId,
        prompt: String,
        delivery: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    ) -> LiveFuture<'_, Result<plakous::agent::TurnResultHandle, String>> {
        self.inner.restart(driver, command, prompt, delivery)
    }
    fn release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
    ) -> LiveFuture<'static, crate::hosted::topology_runtime::LiveRelease> {
        self.inner.release(driver)
    }
    fn cancel_and_release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        dispatched: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> LiveFuture<'static, crate::hosted::topology_runtime::LiveRelease> {
        Box::pin(async move {
            let release = self.inner.cancel_and_release(driver, dispatched).await;
            assert!(release.failure.is_none());
            self.released.notify_one();
            std::future::pending().await
        })
    }
}

/// A child's scripted runtime: the pi coding packs, or, for a script that
/// seals family artifacts (a provider program's tool batch), the loopback
/// effect under the managed artifact fixture. That effect parks at its
/// dispatch: for the owner until it is killed, for a restored owner until
/// its turn is cancelled. The loopback runtime has no tool projection, so
/// the product's reopen refuses it and its test opens the session itself.
fn child_binding(
    root: &Path,
    plan: &Arc<ScriptPlan>,
    restored: bool,
) -> Result<plakous::sessions::SessionRuntimeBinding, Box<dyn std::error::Error + Send + Sync>> {
    use plakous_offline_crash_harness::protocol::CrashBoundary;
    let evidence = root.join("dispatch.jsonl");
    if !plan.seal_family_artifacts {
        let controller =
            BoundaryController::quiet_from_evidence_path(CrashBoundary::None, evidence)?;
        return scripted_pi_runtime_binding(root, controller, plan);
    }
    let controller = if restored {
        BoundaryController::quiet_gated_from_evidence_path(
            CrashBoundary::EffectDispatch,
            evidence,
            root.join("never-release"),
        )?
    } else {
        BoundaryController::quiet_from_evidence_path(CrashBoundary::EffectDispatch, evidence)?
    };
    scripted_artifact_runtime_binding(root, controller, plan)
}

struct Fixture {
    runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    parent: SpawnParent,
    root: PathBuf,
    tree_id: String,
    plan: Arc<ScriptPlan>,
    reopen_attempts: Arc<AtomicUsize>,
    retry_started: Arc<tokio::sync::Notify>,
    restored: bool,
}

impl Fixture {
    fn new(root: &Path, mode: &str, gate: Option<&GateHandle>, restored: bool) -> Self {
        std::fs::create_dir_all(root.join("plak")).unwrap();
        let tree_id = format!("child-sigkill-{mode}");
        let gate = gate.map_or_else(
            || json!({"file": root.join("never-release")}),
            |gate| serde_json::to_value(gate.script()).unwrap(),
        );
        let held = json!({"stream": [{"gate": gate}], "output": {"text": "must not redispatch"}});
        let certified = mode == "certified";
        let batch = mode == "batch";
        let steps = if batch {
            json!([
                {"output": {"tool": {"name": "loopback_effect", "arguments": {}, "programmatic": true}}, "finish": "tool_calls"},
                {"output": {"text": "must not redispatch"}}
            ])
        } else if certified && restored {
            json!([{"output": {"text": "certified terminal"}}])
        } else if certified {
            json!([
                {"output": {"tool": {"name": "write", "arguments": {"path": "child.txt", "content": "one effect"}}}, "finish": "tool_calls"},
                {"output": {"text": "certified terminal"}}
            ])
        } else if matches!(mode, "wake" | "wake-decision") && restored {
            json!([{"output": {"text": "relaunch terminal"}}])
        } else if mode == "wake-decision" {
            json!([
                {"output": {"text": "park point"}},
                {"output": {"tool": {"name": "write", "arguments": {"path": "child.txt", "content": "one effect"}}}, "finish": "tool_calls"},
                {"output": {"text": "decided"}}
            ])
        } else if mode == "wake" {
            json!([{"output": {"text": "park point"}}, held])
        } else if matches!(mode, "idle" | "wake-prepared") {
            json!([{"output": {"text": "park point"}}, {"output": {"text": "relaunch terminal"}}])
        } else {
            json!([held])
        };
        let plan: Arc<ScriptPlan> = Arc::new(
            serde_json::from_value(json!({"version": 1, "steps": steps,
                "seal_family_artifacts": batch,
                "tool_policy": if certified || mode == "wake-decision" { "decision_required" } else { "allow" }
            }))
            .unwrap(),
        );
        let roots = ProductStateRoots::with_doubles(root.join("plak"), root.join("state"));
        let reopen_attempts = Arc::new(AtomicUsize::new(0));
        let retry_started = Arc::new(tokio::sync::Notify::new());
        let binding = crate::hosted::runtime::test_kit::SwitchableChildRuntime::new({
            let root = root.to_owned();
            let plan = plan.clone();
            let reopen_attempts = reopen_attempts.clone();
            let retry_started = retry_started.clone();
            Arc::new(move |_, _, _| {
                if restored && reopen_attempts.fetch_add(1, Ordering::SeqCst) >= 1 {
                    retry_started.notify_one();
                }
                child_binding(&root, &plan, restored).map_err(|error| error.to_string())
            })
        });
        let roots = binding.with_roots(roots);
        let store = Arc::new(SqliteTreeStore::open(&root.join("tree.sqlite3")).unwrap());
        let tree = if restored {
            ProductAgentTree::reopen(store.load(&tree_id).unwrap().unwrap())
        } else {
            ProductAgentTree::bootstrap_root_for_test(
                &tree_id,
                "root",
                "owner",
                root.to_owned(),
                "selected-tuple",
                WriterMode::SingleLease,
            )
            .unwrap()
        };
        let runtime =
            crate::hosted::topology_runtime::insert_root_with(&tree_id, tree, store, None)
                .block()
                .unwrap();
        let parent = SpawnParent::Api(ApiTopologyParent {
            root_profile: None,
            created_output_bound: None,
            prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
            product_home: None,
            tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
            workspace_root: root.to_owned(),
            cwd: root.to_owned(),
            plan_state_authority: tree_id.clone(),
            composition: CompositionSelection::Direct,
            topology_tree_id: Some(tree_id.clone()),
            topology_caller_id: None,
            state_roots: roots,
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
        runtime.remember_rejoin_spec(Arc::new(parent.clone()));
        Self {
            runtime,
            parent,
            root: root.to_owned(),
            tree_id,
            plan,
            reopen_attempts,
            retry_started,
            restored,
        }
    }

    fn binding(&self) -> plakous::sessions::SessionRuntimeBinding {
        child_binding(&self.root, &self.plan, self.restored).unwrap()
    }

    async fn cut(&self, mode: &str, gate: &GateHandle) {
        let id = self
            .runtime
            .mutate_then_emit(false, {
                let mode = mode.to_owned();
                move |tree| {
                    let name =
                        crate::hosted::agent_tree_protocol::TemplateName::parse("review").unwrap();
                    let mut binding = tree.current_epoch().binding(&name).unwrap().clone();
                    binding.max_turns = Some(if mode == "wake-decision" {
                        3
                    } else if matches!(mode.as_str(), "wake" | "idle" | "wake-prepared") {
                        2
                    } else {
                        1
                    });
                    tree.pin_template("review", binding);
                    tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                        .map(|spawned| spawned.agent_id)
                        .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        let sessions = self.parent.state_roots().runtime_sessions().unwrap();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                spawn_child_operation_id(&self.tree_id, &id).unwrap(),
                self.binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("new child")
        };
        std::fs::write(
            self.root.join("created-locator"),
            session.locator().to_string(),
        )
        .unwrap();
        self.runtime
            .mutate_then_emit(false, {
                let (id, locator) = (id.clone(), session.locator().to_string());
                move |tree| {
                    tree.record_child_session(&id, &locator)
                        .map_err(|error| error.message)?;
                    tree.record_command(crate::hosted::agent_tree::AgentCommand::intent(
                        "child-crash:start",
                        &id,
                        tree.attempt(&id).map(|attempt| attempt.attempt_id.clone()),
                        crate::hosted::agent_tree::AgentCommandKind::Start,
                        "assignment",
                        Vec::new(),
                    ))
                    .map_err(|error| error.message)
                }
            })
            .await
            .unwrap();
        let submission = session
            .agent()
            .start(CommandId::new("child-crash:start").unwrap(), "assignment")
            .await
            .unwrap();
        let result = submission.result().unwrap().clone();
        let turn = result.turn_id();
        let control = submission.turn().unwrap().control();
        if matches!(mode, "wake" | "idle" | "wake-prepared" | "wake-decision") {
            result.result().await.unwrap();
            self.runtime
                .mutate_then_emit_borrowed_for_test(false, |tree| {
                    if mode != "idle" {
                        tree.send_agent_message(
                            "root",
                            &SendAgentMessageRequest {
                                acknowledge_recovery: None,
                                refresh: None,
                                agent_id: id.clone(),
                                message: "wake now".into(),
                                purpose: None,
                                priority: None,
                                in_reply_to: None,
                                output_schema_json: None,
                            },
                            None,
                        )
                        .map_err(|error| error.message)?;
                    }
                    tree.record_child_finalization(
                        &id,
                        &turn.to_string(),
                        crate::hosted::agent_tree::ChildFinalizationDecision::Park,
                        true,
                        None,
                    )
                    .map_err(|error| error.message)
                })
                .await
                .unwrap();
        } else if mode == "batch" {
            // The batch's effect parks at its dispatch.
            tokio::time::timeout(Duration::from_secs(20), async {
                while !plakous_offline_crash_harness::evidence::read_evidence(
                    self.root.join("dispatch.jsonl"),
                )
                .unwrap_or_default()
                .iter()
                .any(|row| {
                    row.kind
                        == plakous_offline_crash_harness::evidence::EvidenceKind::EffectDispatched
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        } else if mode == "certified" {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let view = session
                        .agent()
                        .attach(plakous::agent::ViewRequest::metadata())
                        .await
                        .unwrap();
                    if !view.snapshot().pending_effect_decisions().is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        } else {
            gate.entered().await;
        }
        let feed =
            crate::hosted::agent::read_tree_feed(&sessions, session.locator().session_id(), 0)
                .await
                .unwrap();
        self.runtime
            .mutate_then_emit_borrowed_for_test(false, |tree| {
                feed.apply(tree, &id)
                    .map(|_| ())
                    .map_err(|error| error.message)
            })
            .await
            .unwrap();
        if matches!(mode, "idle" | "wake-prepared") {
            if mode == "wake-prepared" {
                let command = self
                    .runtime
                    .read(|tree| crate::hosted::agent::park::wake_command(tree, &id).unwrap())
                    .unwrap();
                crate::hosted::agent::ledger::ChildLedger::new(self.runtime.driver(), &id)
                    .prepare(CommandIntent {
                        command_id: &command,
                        kind: CommandKind::Wake,
                        base_text: crate::hosted::child_prompts::PLAK_CHILD_WAKE_PROMPT,
                        batch: BatchRule::WakeAll,
                    })
                    .await
                    .unwrap();
            }
            cut_ready(&id).await;
        }
        let identity = ChildTurnIdentity {
            attempt: self
                .runtime
                .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
                .unwrap(),
            turn,
        };
        let attached = AttachedCodingSession {
            output_bound_rederived: None,
            reachability_probe: None,
            sessions: sessions.clone(),
            locator: session.locator(),
            opened: Some(session),
            recovered_turn: None,
            topology_owner: None,
        };
        let released = Arc::new(tokio::sync::Notify::new());
        let live: Box<dyn crate::hosted::topology_runtime::LiveChildHandle> =
            Box::new(crate::hosted::agent::live::ChildActorHandle::new(
                &crate::hosted::TaskSet::new(),
                attached,
                turn,
                control,
            ));
        let live = if matches!(mode, "retire-unpublished" | "retire-tool") {
            Box::new(UnpublishedRelease {
                inner: live,
                released: released.clone(),
            }) as Box<dyn crate::hosted::topology_runtime::LiveChildHandle>
        } else {
            live
        };
        self.runtime
            .try_occupy_live(id.clone(), live)
            .await
            .map_err(|_| "live slot")
            .unwrap();
        if mode.starts_with("retire-") {
            if mode == "retire-tool" {
                let outcome = crate::hosted::agent_tree_tools::invoke_granted_topology_tool_on(
                    self.runtime.driver().clone(),
                    "root".into(),
                    "close_agent",
                    &json!({"agent_id": id}),
                    "retirement-cut".into(),
                    crate::hosted::agent_tree_tools::TopologyHostPorts {
                        controller: Some(Arc::new(CancelOnly(
                            crate::hosted::agent::children::ProductLiveCanceller {
                                runtime: self.runtime.clone(),
                            },
                        ))),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                assert_eq!(outcome.kind(), plakous::tools::ToolOutcomeKind::Success);
                released.notified().await;
                self.runtime
                    .read(|tree| {
                        let receipt = &tree.operations()["retirement-cut"];
                        assert!(receipt.terminal_response.is_none());
                        assert!(receipt.terminal_code.is_none());
                    })
                    .unwrap();
                cut_ready(&id).await;
            }
            let request = crate::hosted::agent_tree_protocol::AttemptScopedRequest {
                agent_id: id.clone(),
                expected_attempt_id: Some(identity.attempt.clone()),
            };
            let closed = self
                .runtime
                .mutate_then_emit(false, {
                    let request = request.clone();
                    move |tree| {
                        tree.prepare_operation("retirement-cut", "root", "close_agent", &request)
                            .map_err(|error| error.message)?;
                        tree.close_agent("root", &request, None)
                            .map_err(|error| error.message)
                    }
                })
                .await
                .unwrap();
            if mode == "retire-intent" {
                cut_ready(&id).await;
            }
            let join = self
                .runtime
                .begin_cancel_live_many(std::slice::from_ref(&id))
                .await;
            if mode == "retire-unpublished" {
                released.notified().await;
                assert!(self.runtime.live.lock().await.contains_key(&id));
                cut_ready(&id).await;
            }
            assert!(join.await.is_clean());
            self.runtime
                .mutate_then_emit(false, {
                    let closed = closed.clone();
                    move |tree| {
                        tree.remember_success(
                            "retirement-cut",
                            "root",
                            "close_agent",
                            &request,
                            &closed,
                        )
                        .map_err(|error| error.message)
                    }
                })
                .await
                .unwrap();
            cut_ready(&id).await;
        }
        if matches!(mode, "wake" | "wake-decision") {
            if let Some(trace) = std::env::var_os("PLAK_TEST_COMMIT_TRACE") {
                let ordinal = trace_rows(Path::new(&trace))
                    .into_iter()
                    .filter(|row| row["store"] == "runtime" && row["indexed"] == true)
                    .filter_map(|row| row["store_ordinal"].as_u64())
                    .max()
                    .unwrap();
                std::fs::write(self.root.join("before-wake-ordinal"), ordinal.to_string()).unwrap();
                std::fs::write(self.root.join("child-id"), &id).unwrap();
            }
            assert!(matches!(
                crate::hosted::agent::park::turn_end(
                    self.runtime.driver(),
                    &self.runtime.live,
                    &id,
                    &identity,
                    &crate::hosted::agent::park::Arrivals::new()
                )
                .await,
                crate::hosted::agent::park::TurnEnd::Park
            ));
            assert!(matches!(
                crate::hosted::agent::park::park_until_wake(
                    self.runtime.driver(),
                    &self.runtime.live,
                    &id,
                    &identity,
                    &crate::hosted::agent::park::Arrivals::new()
                )
                .await,
                crate::hosted::agent::park::ParkEnd::Woken(..)
            ));
            if mode == "wake-decision" {
                // The woken turn waits at its write's effect decision.
                tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let agent = self
                            .runtime
                            .live
                            .lock()
                            .await
                            .get(&id)
                            .and_then(crate::hosted::topology_runtime::LiveChildHandle::agent);
                        if let Some(agent) = agent
                            && !agent
                                .attach(plakous::agent::ViewRequest::metadata())
                                .await
                                .unwrap()
                                .snapshot()
                                .pending_effect_decisions()
                                .is_empty()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            } else {
                gate.entered().await;
            }
            cut_ready(&id).await;
        }
        cut_ready(&id).await;
    }

    /// The custody take's `recover_node` runs, then what they left. A child
    /// whose turn ended on its own reported to the root; one whose owner was
    /// lost is interrupted with its attempt open and reports nothing.
    async fn recover(&self, id: &str, after: After) {
        super::super::children::recover_owed_children(&self.parent, &self.runtime).await;
        let _ = super::recover_tree(&self.tree_id).await;
        let commands = self.commands();
        let attempts = self.runtime.read(|tree| tree.attempts().len()).unwrap();
        let recoverer = super::ProductChildRecoverer {
            parent: self.parent.clone(),
            runtime: self.runtime.clone(),
        };
        self.runtime
            .read(|tree| {
                assert!(!tree.recovery_owed(id), "recover_node ran");
                let attempt = tree.attempt(id).unwrap();
                match after {
                    After::Settled => {
                        assert!(attempt.status.is_stopped());
                        assert_eq!(tree.pending_mail("root").len(), 1);
                    }
                    After::OwnerLost { .. } => {
                        assert_eq!(tree.node(id).unwrap().status, NodeStatus::Interrupted);
                        assert_eq!(
                            attempt.status,
                            crate::hosted::agent_tree_protocol::AttemptStatus::Running
                        );
                        assert_eq!(attempt.failure, None);
                        // The mark precedes the fold of a turn the open
                        // abandoned, so the interrupt keeps its cause.
                        let view = crate::hosted::agent_tree::view::project_tree_view(tree);
                        assert_eq!(
                            view.nodes
                                .iter()
                                .find(|node| node.agent_id == id)
                                .unwrap()
                                .interrupt_cause,
                            Some(plakous_host_protocol::views::InterruptCauseView::OwnerLost)
                        );
                        assert_eq!(
                            tree.pending_mail("root"),
                            [] as [crate::orchestration::tree::MailRecord; 0]
                        );
                    }
                }
            })
            .unwrap();
        let before = self.abandonments(id).await;
        assert_eq!(
            before,
            usize::from(matches!(after, After::OwnerLost { abandoned: true }))
        );
        let outcome = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match recoverer.recover(id.into(), None).await {
                    Err(error) if error.code == TopologyErrorCode::RecoveryOwnerLive => {
                        tokio::task::yield_now().await;
                    }
                    result => break result.unwrap(),
                }
            }
        })
        .await
        .expect("the asynchronous retirement owner settles within 20 seconds");
        assert!(!outcome.recovered);
        let _ = super::recover_tree(&self.tree_id).await;
        assert_eq!(self.abandonments(id).await, before);
        assert_eq!(self.commands(), commands);
        self.runtime
            .read(|tree| {
                assert_eq!(
                    tree.pending_mail("root").len(),
                    usize::from(after == After::Settled)
                );
                assert_eq!(tree.attempts().len(), attempts);
            })
            .unwrap();
        crate::hosted::topology_runtime::force_release(&self.tree_id).await;
    }

    fn commands(&self) -> Vec<crate::hosted::agent_tree::AgentCommand> {
        self.runtime
            .read(|tree| tree.commands().values().cloned().collect())
            .unwrap()
    }

    async fn abandonments(&self, id: &str) -> usize {
        use plakous::sessions::feed::{
            FeedCancelCause, FeedCursor, FeedFact, FeedPage, FeedPageRequest, FeedSeq,
            FeedTurnOutcome,
        };
        let locator: plakous::sessions::SessionLocator = self
            .runtime
            .read(|tree| {
                tree.node(id)
                    .unwrap()
                    .session_locator
                    .as_ref()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .unwrap();
        let sessions = self.parent.state_roots().runtime_sessions().unwrap();
        let mut cursor = FeedSeq::ZERO;
        let mut found = 0;
        loop {
            let FeedPage::Records { records, .. } = sessions
                .feed_page(FeedPageRequest::after(FeedCursor::new(
                    locator.session_id(),
                    cursor,
                )))
                .await
                .unwrap()
            else {
                break;
            };
            if records.is_empty() {
                break;
            }
            for record in records {
                cursor = record.header().seq;
                found += record
                    .facts()
                    .iter()
                    .filter(|fact| {
                        matches!(
                            fact,
                            FeedFact::TurnTerminal {
                                outcome: FeedTurnOutcome::Cancelled {
                                    cause: FeedCancelCause::Abandoned { .. }
                                },
                                ..
                            }
                        )
                    })
                    .count();
            }
        }
        found
    }
}

/// What [`Fixture::recover`] expects of the recovered child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum After {
    /// Its turn ended in this process and reported.
    Settled,
    /// The lost owner's turn is gone (`abandoned` when the reopen closed
    /// one): interrupted, attempt open, nothing reported.
    OwnerLost { abandoned: bool },
}

async fn cut_ready(id: &str) -> ! {
    println!("{READY} {id}");
    std::io::stdout().flush().unwrap();
    std::future::pending::<()>().await;
    unreachable!()
}

fn kill_owner(root: &Path, mode: &str) -> String {
    let mut child = spawn_owner(root, mode);
    let id = await_owner(&mut child, mode);
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    id
}

fn spawn_owner(root: &Path, mode: &str) -> std::process::Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "hosted::agent::recovery::crash_tests::child_process",
            "--ignored",
            "--nocapture",
        ])
        .env(ROOT_ENV, root)
        .env(MODE_ENV, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if root.join("trace-enabled").exists() {
        command.env("PLAK_TEST_COMMIT_TRACE", root.join("commits.jsonl"));
    }
    if let Ok(cut) = std::fs::read_to_string(root.join("kill-ordinal")) {
        command.env("PLAK_TEST_COMMIT_KILL", format!("runtime:{}", cut.trim()));
    }
    command.spawn().unwrap()
}

fn trace_rows(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn child_wake_admitted_before_dispatch_is_abandoned_without_duplicate_admission() {
    let pilot = tempfile::tempdir().unwrap();
    std::fs::write(pilot.path().join("trace-enabled"), "").unwrap();
    kill_owner(pilot.path(), "wake");
    let previous: u64 = std::fs::read_to_string(pilot.path().join("before-wake-ordinal"))
        .unwrap()
        .parse()
        .unwrap();
    let cut = trace_rows(&pilot.path().join("commits.jsonl"))
        .into_iter()
        .find(|row| {
            row["store"] == "runtime"
                && row["indexed"] == true
                && row["store_ordinal"].as_u64().unwrap() > previous
        })
        .unwrap()["store_ordinal"]
        .as_u64()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("trace-enabled"), "").unwrap();
    std::fs::write(root.path().join("kill-ordinal"), cut.to_string()).unwrap();
    let output = spawn_owner(root.path(), "wake").wait_with_output().unwrap();
    assert_eq!(
        output.status.signal(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = std::fs::read_to_string(root.path().join("child-id")).unwrap();
    let count = || {
        plakous_offline_crash_harness::evidence::read_evidence(root.path().join("dispatch.jsonl"))
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.kind
                    == plakous_offline_crash_harness::evidence::EvidenceKind::ProviderDispatched
            })
            .count()
    };
    assert_eq!(
        count(),
        1,
        "wake dispatch must not have happened at the cut"
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let fixture = Fixture::new(root.path(), "wake", None, true);
        let locator = fixture
            .runtime
            .read(|tree| {
                tree.node(&id)
                    .unwrap()
                    .session_locator
                    .as_ref()
                    .unwrap()
                    .parse::<plakous::sessions::SessionLocator>()
                    .unwrap()
            })
            .unwrap();
        let sessions = fixture.parent.state_roots().runtime_sessions().unwrap();
        let feed = crate::hosted::agent::read_tree_feed(&sessions, locator.session_id(), 0)
            .await
            .unwrap();
        assert_eq!(
            feed.records
                .iter()
                .flat_map(plakous::sessions::feed::FeedRecord::facts)
                .filter(|fact| matches!(
                    fact,
                    plakous::sessions::feed::FeedFact::CommandAccepted { .. }
                ))
                .count(),
            2,
            "the cut must follow durable wake admission"
        );
        fixture
            .recover(&id, After::OwnerLost { abandoned: true })
            .await;
    });
    assert_eq!(
        count(),
        1,
        "an admitted but unstarted wake is honestly abandoned, not replayed"
    );
}

fn await_owner(child: &mut std::process::Child, mode: &str) -> String {
    let stdout = child.stdout.take().unwrap();
    let (sent, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if let Some((_, id)) = line.unwrap().split_once(&format!("{READY} ")) {
                let _ = sent.send(id.trim().to_owned());
            }
        }
    });
    ready
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|error| {
            let _ = child.kill();
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("{mode}: {error}: {stderr}")
        })
}

/// `recover_node` over an owed child whose lost turn waits at an effect
/// decision (a first-turn barrier on its assignment): the take's open closes
/// that turn as abandoned with cause `process_lost`, nothing started, never
/// restoring or cancelling it, so nothing tells the child not to act on its
/// assignment; the child is interrupted with cause `owner_lost` and nothing
/// dispatches again. This child's attempt spent its one turn, so it holds no
/// continuation and stays interrupted for its parent.
#[test]
fn an_owed_child_at_a_decision_barrier_is_closed_as_abandoned_and_marked_owner_lost() {
    let root = tempfile::tempdir().unwrap();
    let id = kill_owner(root.path(), "certified");
    let dispatched = || {
        plakous_offline_crash_harness::evidence::read_evidence(root.path().join("dispatch.jsonl"))
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.kind
                    == plakous_offline_crash_harness::evidence::EvidenceKind::ProviderDispatched
            })
            .count()
    };
    let before = dispatched();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let fixture = Fixture::new(root.path(), "certified", None, true);
        assert!(
            fixture
                .runtime
                .read(|tree| tree.recovery_owed(&id))
                .unwrap(),
            "a bound turn is owed a recover_node"
        );
        super::super::children::recover_owed_children(&fixture.parent, &fixture.runtime).await;
        assert!(
            !fixture.runtime.live.lock().await.contains_key(&id),
            "not rejoined"
        );
        let locator = fixture
            .runtime
            .read(|tree| {
                assert!(!tree.recovery_owed(&id));
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
                assert_eq!(tree.attempt(&id).unwrap().turn_id, None);
                let view = crate::hosted::agent_tree::view::project_tree_view(tree);
                assert_eq!(
                    view.nodes
                        .iter()
                        .find(|node| node.agent_id == id)
                        .unwrap()
                        .interrupt_cause,
                    Some(plakous_host_protocol::views::InterruptCauseView::OwnerLost)
                );
                assert_eq!(tree.loss_continuation(&id), None, "a spent attempt");
                tree.node(&id)
                    .unwrap()
                    .session_locator
                    .as_ref()
                    .unwrap()
                    .parse::<plakous::sessions::SessionLocator>()
                    .unwrap()
            })
            .unwrap();
        let sessions = fixture.parent.state_roots().runtime_sessions().unwrap();
        let feed = crate::hosted::agent::read_tree_feed(&sessions, locator.session_id(), 0)
            .await
            .unwrap();
        let outcomes = feed
            .records
            .iter()
            .flat_map(plakous::sessions::feed::FeedRecord::facts)
            .filter_map(|fact| match fact {
                plakous::sessions::feed::FeedFact::TurnTerminal { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(
                outcomes.as_slice(),
                [plakous::sessions::feed::FeedTurnOutcome::Cancelled {
                    cause: plakous::sessions::feed::FeedCancelCause::Abandoned {
                        claim: plakous::agent::AbandonedTurnClaim::NothingStarted,
                        cause: plakous::agent::AbandonmentCause::ProcessLost,
                        ..
                    },
                }]
            ),
            "the barrier's turn ends abandoned, never as a requested cancel: {outcomes:?}"
        );
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    });
    assert_eq!(
        dispatched(),
        before,
        "the barrier's turn never dispatched again"
    );
    assert!(
        !root.path().join("child.txt").exists(),
        "its pending effect never ran"
    );
}

/// The outcomes of every turn terminal in a child session's feed.
async fn terminal_causes(
    fixture: &Fixture,
    session: plakous::model::SessionId,
) -> Vec<plakous::sessions::feed::FeedTurnOutcome> {
    let sessions = fixture.parent.state_roots().runtime_sessions().unwrap();
    crate::hosted::agent::read_tree_feed(&sessions, session, 0)
        .await
        .unwrap()
        .records
        .iter()
        .flat_map(plakous::sessions::feed::FeedRecord::facts)
        .filter_map(|fact| match fact {
            plakous::sessions::feed::FeedFact::TurnTerminal { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect()
}

/// Kills a "batch" owner at its runtime commit `cut` and opens the child
/// session it left; `Some` when that open restored a turn.
async fn open_batch_cut(
    root: &Path,
    cut: u64,
) -> Option<(
    Fixture,
    String,
    AttachedCodingSession,
    plakous::agent::RecoveredTurnHandle,
)> {
    use plakous::sessions::{OpenSessionOutcome, OpenSessionRequest, SessionOperationId};
    std::fs::write(root.join("trace-enabled"), "").unwrap();
    std::fs::write(root.join("kill-ordinal"), cut.to_string()).unwrap();
    let output = spawn_owner(root, "batch").wait_with_output().unwrap();
    assert_eq!(
        output.status.signal(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created = std::fs::read_to_string(root.join("created-locator"))
        .ok()?
        .parse::<plakous::sessions::SessionLocator>()
        .unwrap();
    let fixture = Fixture::new(root, "batch", None, true);
    let id = fixture
        .runtime
        .read(|tree| {
            tree.nodes()
                .keys()
                .find(|id| id.as_str() != "root")
                .cloned()
        })
        .unwrap()?;
    let sessions = fixture.parent.state_roots().runtime_sessions().unwrap();
    let open = |locator, operation: &str| {
        sessions.open(OpenSessionRequest::new(
            SessionOperationId::new(operation).unwrap(),
            locator,
            fixture.binding(),
        ))
    };
    // The lost owner advanced the head past the created locator.
    let opened = match open(created, "batch:take").await {
        Err(error) => open(error.current_locator()?, "batch:take-head").await,
        opened => opened,
    };
    let Ok(OpenSessionOutcome::RestoredWorking { session, turn, .. }) = opened else {
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
        return None;
    };
    let attached = AttachedCodingSession {
        output_bound_rederived: None,
        reachability_probe: None,
        sessions: sessions.clone(),
        locator: session.locator(),
        opened: Some(session),
        recovered_turn: None,
        topology_owner: None,
    };
    Some((fixture, id, attached, turn))
}

/// The owner-lost mark of a child whose lost turn is a provider program's
/// tool batch: the take's open restores the batch (no closure row settles a
/// program's calls), and `mark_restored_lost` abandons the restored turn
/// with its previous owner's cause. Its one terminal is `Cancelled` with the
/// abandonment report, never a requested cancel's. A batch a planned handoff
/// let go is abandoned as interrupted; one the process lost, as process
/// lost. The owner is killed at the latest runtime commit whose head an open
/// still restores, found from a pilot that parks in the batch's effect.
#[test]
fn an_owed_childs_restored_tool_batch_is_abandoned_with_its_owners_cause() {
    let pilot = tempfile::tempdir().unwrap();
    std::fs::write(pilot.path().join("trace-enabled"), "").unwrap();
    kill_owner(pilot.path(), "batch");
    let last = trace_rows(&pilot.path().join("commits.jsonl"))
        .into_iter()
        .filter(|row| row["store"] == "runtime" && row["indexed"] == true)
        .filter_map(|row| row["store_ordinal"].as_u64())
        .max()
        .unwrap();
    let executor = tokio::runtime::Runtime::new().unwrap();
    let mut cut = None;
    for candidate in (1..=last).rev() {
        let root = tempfile::tempdir().unwrap();
        if let Some((fixture, ..)) = executor.block_on(open_batch_cut(root.path(), candidate)) {
            executor.block_on(crate::hosted::topology_runtime::force_release(
                &fixture.tree_id,
            ));
            cut = Some(candidate);
            break;
        }
    }
    let cut = cut.expect("some cut restores the hosted tool batch");
    for handoff in [false, true] {
        let root = tempfile::tempdir().unwrap();
        executor.block_on(async {
            let (fixture, id, attached, turn) =
                open_batch_cut(root.path(), cut).await.expect("the cut restores");
            let session = attached.locator.session_id();
            assert_eq!(terminal_causes(&fixture, session).await, []);
            if handoff {
                // The planned handoff the lost owner recorded on its running
                // child, before it let the turn go.
                let turn_id = turn.turn_id().to_string();
                fixture
                    .runtime
                    .mutate_then_emit_borrowed_for_test(false, |tree| {
                        tree.set_active_turn(&id, true)
                            .map_err(|error| error.message.clone())?;
                        tree.bind_attempt_turn(&id, &turn_id)
                            .map_err(|error| error.message.clone())?;
                        tree.record_handoff()
                            .map(|_| ())
                            .map_err(|error| error.message)
                    })
                    .await
                    .unwrap();
                assert!(
                    fixture
                        .runtime
                        .read(|tree| tree.turn_handed_off(&id))
                        .unwrap()
                );
            }
            super::super::children::mark_restored_lost(&fixture.runtime, &id, attached, turn)
                .await;
            let expected = if handoff {
                plakous::agent::AbandonmentCause::Interrupted
            } else {
                plakous::agent::AbandonmentCause::ProcessLost
            };
            let outcomes = terminal_causes(&fixture, session).await;
            assert!(
                matches!(
                    outcomes.as_slice(),
                    [plakous::sessions::feed::FeedTurnOutcome::Cancelled {
                        cause: plakous::sessions::feed::FeedCancelCause::Abandoned { cause, .. },
                    }] if *cause == expected
                ),
                "the restored batch ends abandoned as {expected:?}, never as a requested cancel: {outcomes:?}"
            );
            crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
        });
    }
}

/// A lost wake that waited at an effect decision: the take's open closes
/// its turn as abandoned, never as a requested cancel, so the mail the wake
/// carried is read once and nothing tells the child not to act on it. Under
/// `continue` the child continues once, by a new turn, and the mail is never
/// delivered again.
#[test]
fn a_lost_wake_at_a_decision_has_its_mail_acted_on_exactly_once() {
    let root = tempfile::tempdir().unwrap();
    let id = kill_owner(root.path(), "wake-decision");
    let dispatched = || {
        plakous_offline_crash_harness::evidence::read_evidence(root.path().join("dispatch.jsonl"))
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.kind
                    == plakous_offline_crash_harness::evidence::EvidenceKind::ProviderDispatched
            })
            .count()
    };
    let before = dispatched();
    assert_eq!(before, 2, "the assignment and the wake");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let fixture = Fixture::new(root.path(), "wake-decision", None, true);
        fixture.runtime.set_continue_after_loss(true);
        let _ = super::recover_tree(&fixture.tree_id).await;
        tokio::time::timeout(Duration::from_secs(20), async {
            while dispatched() < before + 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the continuation dispatched");
        // Long enough for a second delivery to show itself.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let locator = fixture
            .runtime
            .read(|tree| {
                assert_eq!(tree.pending_mail(&id).len(), 0, "the mail was read");
                let carriers = tree
                    .commands()
                    .values()
                    .filter(|command| {
                        command.recipient == id
                            && !command.message_ids.is_empty()
                            && command.fact
                                == Some(crate::hosted::agent_tree::CommandFact::Accepted)
                    })
                    .count();
                assert_eq!(carriers, 1, "the mail is carried by the wake alone");
                tree.node(&id)
                    .unwrap()
                    .session_locator
                    .as_ref()
                    .unwrap()
                    .parse::<plakous::sessions::SessionLocator>()
                    .unwrap()
            })
            .unwrap();
        let sessions = fixture.parent.state_roots().runtime_sessions().unwrap();
        let feed = crate::hosted::agent::read_tree_feed(&sessions, locator.session_id(), 0)
            .await
            .unwrap();
        let outcomes = feed
            .records
            .iter()
            .flat_map(plakous::sessions::feed::FeedRecord::facts)
            .filter_map(|fact| match fact {
                plakous::sessions::feed::FeedFact::TurnTerminal { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            outcomes.iter().any(|outcome| matches!(
                outcome,
                plakous::sessions::feed::FeedTurnOutcome::Cancelled {
                    cause: plakous::sessions::feed::FeedCancelCause::Abandoned {
                        cause: plakous::agent::AbandonmentCause::ProcessLost,
                        ..
                    },
                }
            )),
            "{outcomes:?}"
        );
        assert!(
            !outcomes.iter().any(|outcome| matches!(
                outcome,
                plakous::sessions::feed::FeedTurnOutcome::Cancelled {
                    cause: plakous::sessions::feed::FeedCancelCause::Requested,
                }
            )),
            "no turn of the child was closed as a requested cancel: {outcomes:?}"
        );
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    });
    assert_eq!(dispatched(), before + 1, "one continuation, and no replay");
    assert!(
        !root.path().join("child.txt").exists(),
        "the decided-on effect never ran"
    );
}

#[test]
fn child_retirement_sigkill_cuts_recover_closed_once_without_redispatch() {
    for mode in [
        "retire-intent",
        "retire-unpublished",
        "retire-returned",
        "retire-tool",
    ] {
        let root = tempfile::tempdir().unwrap();
        let id = kill_owner(root.path(), mode);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let fixture = Fixture::new(root.path(), mode, None, true);
            let recoverer = super::ProductChildRecoverer {
                parent: fixture.parent.clone(), runtime: fixture.runtime.clone(),
            };
            recoverer.recover(id.clone(), None).await.unwrap();
            let before = fixture.runtime.read(|tree| {
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Closed);
                assert_eq!(tree.attempt(&id).unwrap().status, crate::hosted::agent_tree_protocol::AttemptStatus::Closed);
                assert_eq!(tree.pending_mail("root"), [] as [crate::hosted::agent_tree::MailRecord; 0]);
                let receipt = &tree.operations()["retirement-cut"];
                assert_eq!(receipt.terminal_response.is_some(), mode == "retire-returned");
                (tree.attempts().clone(), tree.messages().clone())
            }).unwrap();
            assert!(!recoverer.recover(id.clone(), None).await.unwrap().recovered);
            assert_eq!(fixture.runtime.read(|tree| (tree.attempts().clone(), tree.messages().clone())).unwrap(), before);
            let evidence = plakous_offline_crash_harness::evidence::read_evidence(root.path().join("dispatch.jsonl")).unwrap();
            assert_eq!(evidence.iter().filter(|row| row.kind == plakous_offline_crash_harness::evidence::EvidenceKind::ProviderDispatched).count(), 1);
            crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
        });
    }
}

#[test]
fn operator_recover_waits_for_a_still_held_child_lease() {
    let root = tempfile::tempdir().unwrap();
    let mut owner = spawn_owner(root.path(), "mid");
    let id = await_owner(&mut owner, "held lease");
    // The live owner process still holds the tree's custody, so no other
    // process may materialize the tree (spec 03 §14). Release it the way the
    // operator's break-glass does: the owner keeps the child session's
    // lease, which is what recovery here must wait on, and any tree write it
    // still offered would be refused.
    let broken = crate::hosted::agent_tree::TreeCustody::break_custody(
        &SqliteTreeStore::open(&root.path().join("tree.sqlite3")).unwrap(),
        "child-sigkill-mid",
    )
    .unwrap();
    assert!(broken.is_some_and(|record| !record.released));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let fixture = Fixture::new(root.path(), "mid", None, true);
        fixture
            .runtime
            .record_then_apply(&id, {
                let id = id.clone();
                move |tree| {
                    tree.record_host_retirement(
                        &id,
                        "retirement could not release the live lease".into(),
                    )
                }
            })
            .await
            .unwrap();
        let recoverer = super::ProductChildRecoverer {
            parent: fixture.parent.clone(),
            runtime: fixture.runtime.clone(),
        };
        let began = tokio::time::Instant::now();
        let recovering = recoverer.recover(id.clone(), None);
        tokio::pin!(recovering);
        // Do not release on a timer: under load the first open might not
        // have reached the live lease yet. The second binding proves the
        // first attempt actually refused and the outer retry ran.
        let early = tokio::select! {
            outcome = &mut recovering => Some(outcome),
            () = fixture.retry_started.notified() => None,
        };
        owner.kill().unwrap();
        owner.wait().unwrap();
        let outcome = match early {
            Some(outcome) => outcome,
            None => recovering.await,
        };
        assert!(fixture.reopen_attempts.load(Ordering::SeqCst) >= 2);
        assert!(
            outcome.unwrap().recovered,
            "the operator's retry must poll rather than immediately refusing a held lease"
        );
        assert!(began.elapsed() >= super::CHILD_LEASE_POLL);
        assert_eq!(fixture.abandonments(&id).await, 1);
        let commands = fixture.commands();
        let attempts = fixture.runtime.read(|tree| tree.attempts().len()).unwrap();
        assert!(!recoverer.recover(id.clone(), None).await.unwrap().recovered);
        assert_eq!(fixture.commands(), commands);
        fixture
            .runtime
            .read(|tree| {
                // Law L: the lost turn interrupts the child, attempt kept,
                // and nothing is reported to the parent.
                assert_eq!(
                    tree.pending_mail("root"),
                    [] as [crate::hosted::agent_tree::MailRecord; 0]
                );
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Interrupted);
                let attempt = tree.attempt(&id).unwrap();
                assert_eq!(
                    attempt.status,
                    crate::hosted::agent_tree_protocol::AttemptStatus::Running
                );
                assert_eq!(attempt.failure, None);
                assert_eq!(tree.attempts().len(), attempts);
            })
            .unwrap();
        crate::hosted::topology_runtime::force_release(&fixture.tree_id).await;
    });
}

#[test]
#[ignore = "subprocess helper for child SIGKILL matrix"]
fn child_process() {
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("fixture root"));
    let mode = std::env::var(MODE_ENV).expect("fixture mode");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let gate = GateHandle::new();
        let fixture = Fixture::new(&root, &mode, Some(&gate), false);
        fixture.cut(&mode, &gate).await;
    });
}

#[test]
fn child_sigkill_wake_and_mid_turn_recover_once_without_redispatch() {
    for mode in ["wake", "mid", "idle", "wake-prepared"] {
        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hosted::agent::recovery::crash_tests::child_process",
                "--ignored",
                "--nocapture",
            ])
            .env(ROOT_ENV, root.path())
            .env(MODE_ENV, mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let ready_prefix = format!("{READY} ");
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if let Some((_, id)) = line.split_once(ready_prefix.as_str()) {
                    let _ = sent.send(id.trim().to_owned());
                }
            }
        });
        let ready = received.recv_timeout(Duration::from_secs(45));
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        reader.join().unwrap();
        let id = ready.unwrap_or_else(|error| {
            panic!(
                "{mode}: {error}; {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(output.status.signal(), Some(9));
        let count = || {
            plakous_offline_crash_harness::evidence::read_evidence(
                root.path().join("dispatch.jsonl"),
            )
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.kind
                    == plakous_offline_crash_harness::evidence::EvidenceKind::ProviderDispatched
            })
            .count()
        };
        let before = count();
        assert_eq!(
            before,
            match mode {
                "wake" => 2,
                _ => 1,
            }
        );
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let fixture = Fixture::new(root.path(), mode, None, true);
            fixture
                .recover(
                    &id,
                    After::OwnerLost {
                        abandoned: matches!(mode, "wake" | "mid"),
                    },
                )
                .await;
        });
        assert_eq!(
            count(),
            before,
            "{mode}: nothing the lost owner left dispatches again: a parked child, \
             even one with a prepared wake, is interrupted rather than woken"
        );
    }
}
