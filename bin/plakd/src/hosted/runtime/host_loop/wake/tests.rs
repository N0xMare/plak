#![allow(clippy::unwrap_used, reason = "offline host assertions")]
use crate::hosted::runtime::test_kit::BlockOn as _;

use super::*;
use crate::hosted::agent_tree::{MailDurableState, ProductAgentTree};
use crate::hosted::agent_tree_protocol::{
    MessagePurpose, SendAgentMessageRequest, SpawnAgentRequest, SubmitResultRequest, WriterMode,
};
use crate::hosted::runtime::test_kit::TestExtension;
use crate::hosted::runtime::test_support::fresh_injected_attached_host;
use crate::hosted::sessions::QueueDrainState;
use crate::hosted::surface_protocol::HostEvent;
use crate::hosted::surface_protocol::{HostEventReceiver, UserAction, UserActionSender};
use std::sync::Arc;

mod starvation;
mod waiting_wakes;

type PendingCut = Box<dyn FnOnce() + Send>;
static PENDING_CUTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, PendingCut>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

pub(super) fn pending_cut(session: &str) {
    let cut = PENDING_CUTS.lock().unwrap().remove(session);
    if let Some(cut) = cut {
        cut();
    }
}

#[test]
fn placement_hold_run_until_idle_retries_deferred_mail_without_interrupting_the_result() {
    with_host(1, |host, _, _, _| {
        let registry = plakous::runner::RunnerRegistry::default();
        registry.configure(plakous::runner::ConfiguredRunner {
            runner_id: "local".into(),
            names: vec!["local".into()],
        });
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let catalog = Arc::new(
            plakous::runner::WorkspaceCatalog::machine(
                vec![workspace.path().to_owned()],
                home.path(),
                false,
            )
            .unwrap(),
        );
        host.role.config.state_roots = host
            .role
            .config
            .state_roots
            .clone()
            .with_runner_readiness(registry.clone(), "local");
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        PENDING_CUTS.lock().unwrap().insert(
            host.role.config.session.id.clone(),
            Box::new({
                let released = released.clone();
                move || {
                    registry.ready_local(catalog, 1).unwrap();
                    released.store(true, std::sync::atomic::Ordering::Release);
                }
            }),
        );
        let mut state = completed_run(25);
        let step = host
            .block(async |host| host.next_run_prompt(&mut state).await)
            .unwrap();
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        assert!(
            matches!(step, HostStep::Prompt { .. }),
            "deferred wake ended the run"
        );
        assert!(matches!(
            state.result,
            Some(Ok(crate::hosted::runtime::OneShotOutcome::Completed { .. }))
        ));
        assert_eq!(submissions(host).len(), 1);
    });
}

fn submissions<P: plakous_host_protocol::ProtocolExtension>(
    host: &RootActor<'_, P>,
) -> Vec<crate::hosted::sessions::projector::Submission> {
    host.role
        .config
        .store
        .load_intents(&host.role.config.session.id)
        .unwrap()
        .submissions
}

fn root_batch<P: plakous_host_protocol::ProtocolExtension>(
    host: &RootActor<'_, P>,
    submission: &crate::hosted::sessions::projector::Submission,
) -> Option<crate::hosted::agent_tree::AgentCommand> {
    let rows = host.role.config.topology_rows();
    let id = super::super::durable_tree_id(&rows, &host.role.config.session);
    crate::hosted::topology_runtime::lookup(&id).and_then(|runtime| {
        runtime
            .read(|tree| tree.command(&submission.command_id).cloned())
            .unwrap()
    })
}

fn accepted<P: plakous_host_protocol::ProtocolExtension>(
    host: &RootActor<'_, P>,
    submission: &crate::hosted::sessions::projector::Submission,
) -> bool {
    host.role
        .config
        .store
        .load_views(&host.role.config.session.id)
        .unwrap()
        .unwrap()
        .state
        .deliveries
        .get(&submission.command_id)
        == Some(&crate::hosted::sessions::projector::Delivery::Accepted)
}

#[test]
fn placement_hold_root_wake_preflight_is_deferred_without_suppression_or_submission() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = fresh_injected_attached_host(dir.path());
    let (_, actions) = crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (events, _) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &actions,
        crate::hosted::runtime::Sender::over(events),
        None,
    )
    .unwrap();
    let roots = host.role.config.state_roots.clone();
    let registry = plakous::runner::RunnerRegistry::default();
    registry.configure(plakous::runner::ConfiguredRunner {
        runner_id: "local".into(),
        names: vec!["local".into()],
    });
    host.role.config.state_roots = roots.clone().with_runner_readiness(registry, "local");
    assert!(matches!(
        host.block(async |host| host.fit_child_wake(WAKE_PROMPT).await)
            .unwrap(),
        WakeFit::Deferred
    ));
    assert_eq!(submissions(&host).len(), 0);
    assert!(!host.role.config.session.child_wake_suppressed);
    host.role.config.state_roots = roots;
    assert!(matches!(
        host.block(async |host| host.fit_child_wake(WAKE_PROMPT).await)
            .unwrap(),
        WakeFit::Fits
    ));
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn notices_only_wake_without_a_tree_carries_ids_not_notice_text() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = fresh_injected_attached_host(dir.path());
    let (_, actions) = crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (events, _) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &actions,
        crate::hosted::runtime::Sender::over(events),
        None,
    )
    .unwrap();
    let job = plakous::tools::JobView {
        number: 3,
        status: plakous::tools::JobStatus::Exited(Some(0)),
        output: "private notice tail".into(),
        command: "npm run dev".into(),
        started_at: plakous::model::Timestamp::new(1_791_115_203, 0).unwrap(),
        owner: "root".into(),
        elapsed: Duration::from_secs(1),
        session_id: [1; 16],
        owner_generation: 1,
    };
    let now = Instant::now();
    host.role.config.auto_continue = false;
    assert!(matches!(
        host.block(async |host| host.try_child_wake_with_jobs(now, vec![job.clone()]).await)
            .unwrap(),
        HostStep::Continue
    ));
    assert_eq!(
        submissions(&host),
        [] as [crate::hosted::sessions::projector::Submission; 0]
    );
    host.role.config.auto_continue = true;
    host.role.config.session.child_wake_suppressed = true;
    assert!(matches!(
        host.block(async |host| host.try_child_wake_with_jobs(now, vec![job.clone()]).await)
            .unwrap(),
        HostStep::Continue
    ));
    assert_eq!(
        submissions(&host),
        [] as [crate::hosted::sessions::projector::Submission; 0]
    );
    host.role.config.session.child_wake_suppressed = false;
    let mut second = job.clone();
    second.number = 4;
    assert!(matches!(
        host.block(async |host| host
            .try_child_wake_with_jobs(now, vec![job.clone(), second.clone()])
            .await)
            .unwrap(),
        HostStep::Continue
    ));
    let (text, _, _) = take_prompt(
        host.block(async |host| {
            host.try_child_wake_with_jobs(now + QUIET_WINDOW, vec![job, second])
                .await
        })
        .unwrap(),
    );
    assert_eq!(
        text,
        "Background processes finished or sub-agent results arrived while you were idle; continue the current task, or reply briefly if nothing remains."
    );
    let intents = host
        .role
        .config
        .store
        .load_intents(&host.role.config.session.id)
        .unwrap();
    let intent = intents.submissions.last().unwrap();
    assert!(intent.command_id.contains("p3"));
    assert!(intent.command_id.contains("p4"));
    assert!(!intent.canonical_command.contains("private notice tail"));
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn idle_escape_suppresses_wake_until_user_prompt() {
    with_host(1, |host, _, actions, _| {
        actions.send(UserAction::Interrupt).unwrap();
        assert!(matches!(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(host.role.config.session.child_wake_suppressed);
        let now = Instant::now();
        for at in [now, now + QUIET_WINDOW] {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
        }
        actions
            .send(UserAction::Prompt("resume work".into()))
            .unwrap();
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
        );
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert!(!host.role.config.session.child_wake_suppressed);
    });
}

#[test]
fn stopped_wake_preflight_persists_operator_stop_not_capacity_failure() {
    with_host(0, |host, _, actions, events| {
        use super::super::prompt::preparation::Stage;
        let controls = actions.clone();
        host.role.prep_hooks.hook = Some((
            Stage::Refresh,
            Box::pin(async move {
                controls.send(UserAction::Interrupt).unwrap();
            }),
        ));
        assert!(
            !host
                .block(async |host| host.preflight_child_wake("host wake").await)
                .unwrap()
        );
        let intents = host
            .role
            .config
            .store
            .load_intents(&host.role.config.session.id)
            .unwrap();
        assert!(matches!(&intents.pause_causes.last().unwrap().value,
            crate::hosted::sessions::projector::HostPauseCause::UnrecordedRefusal {reason} if reason == "preparation stopped; queue paused"));
        assert!(!intents.pause_causes.iter().any(|cause| matches!(
            cause.value,
            crate::hosted::sessions::projector::HostPauseCause::WakePreflightFailed { .. }
        )));
        assert_eq!(
            host.role.config.session.queue_drain_state,
            QueueDrainState::RestoredPaused
        );
        let observed: Vec<_> = events.try_iter().collect();
        assert!(
            !observed
                .iter()
                .any(|event| format!("{event:?}").contains("preflight paused until"))
        );
    });
}

fn completed_run(max_turns: u8) -> super::super::super::oneshot::OneShotState {
    super::super::super::oneshot::OneShotState {
        attempted: true,
        result: Some(Ok(crate::hosted::runtime::OneShotOutcome::Completed {
            assistant: "first answer".into(),
        })),
        run: Some(super::super::super::oneshot::RunState {
            bounds: crate::hosted::runtime::RunBounds {
                max_turns,
                leave_jobs_running: false,
                deadline: None,
            },
            deadline: None,
            turns: 1,
            timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }),
    }
}

#[test]
fn completed_final_run_is_not_bounded_and_drain_is_process_local() {
    with_host(0, |host, _, controls, _| {
        host.role.config.session.queue_drain_state = QueueDrainState::LiveAutoDrain;
        let mut state = completed_run(25);
        state
            .run
            .as_mut()
            .unwrap()
            .timed_out
            .store(true, std::sync::atomic::Ordering::Relaxed);
        controls.send(UserAction::Interrupt).unwrap();
        assert!(matches!(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
            HostStep::Quit
        ));
        assert!(matches!(
            state.result,
            Some(Ok(crate::hosted::runtime::OneShotOutcome::Completed { .. }))
        ));
        assert_eq!(
            host.role.config.session.queue_drain_state,
            QueueDrainState::RestoredPaused
        );
        let stored = host
            .role
            .config
            .store
            .load(&host.role.config.session.id)
            .unwrap();
        assert_eq!(stored.queue_drain_state, QueueDrainState::LiveAutoDrain);
    });
}

#[test]
fn run_continuation_ignores_auto_continue_and_admits_its_own_terminal() {
    with_host(1, |host, _, _, observed| {
        host.role.config.auto_continue = false;
        host.role.config.interactive = false;
        let mut state = completed_run(100);
        let (text, delivery, echoed) = take_prompt(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
        );
        assert!(observed.try_iter().any(|event| matches!(event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. })) if note == "plakd: continuing (turn 2: c1 result)")));
        assert!(matches!(
            host.block(async |host| host
                .run_prompt(text, delivery, echoed, Some(&mut state))
                .await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(matches!(
            state.result,
            Some(Ok(crate::hosted::runtime::OneShotOutcome::Completed { .. }))
        ));
        assert_eq!(host.role.config.session.root_turn_count, 1);
        assert!(matches!(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
            HostStep::Quit
        ));
    });
}

#[test]
fn run_wake_storage_full_exits_once_without_phantom_queue_items() {
    use crate::hosted::runtime::fault_store::{FaultStore, StoreCall, StoreFaults};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct FullSubmission {
        unavailable: AtomicBool,
        attempts: AtomicUsize,
    }
    impl StoreFaults for FullSubmission {
        fn before(
            &self,
            _: StoreCall,
            _: Option<&crate::hosted::sessions::SessionRecord>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn storage_unavailable(&self) -> bool {
            self.unavailable.load(Ordering::Acquire)
        }
        fn refusal(&self, call: StoreCall) -> Option<crate::hosted::error::StoreRefusal> {
            if call != StoreCall::SaveSubmission {
                return None;
            }
            self.attempts.fetch_add(1, Ordering::Relaxed);
            self.unavailable.store(true, Ordering::Release);
            Some(crate::hosted::error::StoreRefusal::StorageFull)
        }
    }

    let jobs = Arc::new(WakeJobFixture::default());
    with_configured_fixture(
        0,
        false,
        |config, _| jobs.configure(config, &[2, 0]),
        |host, runtime, actions, observed| {
            actions.send(UserAction::Prompt("start".into())).unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            jobs.complete(host, 1);
            assert_eq!(host.opened.agent().unwrap().jobs().len(), 2);
            runtime
                .mutate_then_emit(false, |tree| {
                    let child = tree
                        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                        .map_err(|error| error.message)?;
                    tree.set_active_turn(&child.agent_id, true)
                        .map_err(|error| error.message)
                })
                .block()
                .unwrap();
            let _ = observed.try_iter().count();
            let records = host.role.config.store.clone();
            let store = Arc::new(FaultStore::new(records.clone(), FullSubmission::default()));
            host.role.config.store = store.clone();
            let queue = host.role.config.session.pending_queue.clone();
            let before = submissions(host);
            let mut state = completed_run(100);
            state.run.as_mut().unwrap().deadline = Some(Instant::now() + Duration::from_secs(5));
            host.block(async |host| host.drive(Some(&mut state)).await)
                .unwrap();
            assert!(matches!(
                state.result,
                Some(Ok(
                    crate::hosted::runtime::OneShotOutcome::Interrupted { .. }
                ))
            ));
            assert_eq!(store.faults.attempts.load(Ordering::Relaxed), 1);
            assert!(
                host.opened
                    .agent()
                    .unwrap()
                    .jobs()
                    .iter()
                    .all(|job| job.status != plakous::tools::JobStatus::Running)
            );
            assert_eq!(
                runtime.read(|tree| tree.nodes()["c1"].status).unwrap(),
                crate::hosted::agent_tree_protocol::NodeStatus::Interrupted
            );
            assert_eq!(host.role.config.session.pending_queue, queue);
            assert_eq!(
                host.role.config.session.queue_drain_state,
                QueueDrainState::RestoredPaused
            );
            assert_eq!(submissions(host), before);
            assert_eq!(
                records
                    .load(&host.role.config.session.id)
                    .unwrap()
                    .pending_queue,
                queue
            );
            let notices: Vec<_> = observed
                .try_iter()
                .filter_map(|event| match event {
                    HostEvent::Row(TranscriptRow::Notice(row)) => Some(row.text),
                    _ => None,
                })
                .collect();
            assert_eq!(
                notices
                    .iter()
                    .filter(|text| text.contains("storage write unavailable"))
                    .count(),
                1
            );
            assert_eq!(
                notices
                    .iter()
                    .filter(|text| text.as_str() == "plakd: run stopped at storage unavailable")
                    .count(),
                1
            );
            store.faults.unavailable.store(false, Ordering::Release);
            host.role
                .config
                .store
                .save(&mut host.role.config.session)
                .unwrap();
            assert_eq!(
                records
                    .load(&host.role.config.session.id)
                    .unwrap()
                    .pending_queue,
                queue
            );
        },
    );
}

#[test]
fn run_max_turns_stops_before_admitting_a_continuation() {
    with_host(1, |host, _, _, observed| {
        let mut state = completed_run(1);
        assert!(matches!(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
            HostStep::Quit
        ));
        assert!(matches!(
            state.result,
            Some(Ok(crate::hosted::runtime::OneShotOutcome::Bounded { .. }))
        ));
        assert_eq!(host.role.config.session.root_turn_count, 0);
        assert!(observed.try_iter().any(|event| matches!(event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. })) if note == "plakd: run stopped at max-turns 1")));
    });
}

#[test]
fn run_waits_without_a_turn_and_timeout_interrupts_resumable_children() {
    with_host(0, |host, runtime, _, observed| {
        runtime
            .mutate_then_emit(false, |tree| {
                let child = tree
                    .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                    .map_err(|error| error.message)?;
                tree.set_active_turn(&child.agent_id, true)
                    .map_err(|error| error.message)?;
                Ok(())
            })
            .block()
            .unwrap();
        let mut state = completed_run(25);
        state.run.as_mut().unwrap().deadline = Some(Instant::now() + Duration::from_millis(40));
        assert!(matches!(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
            HostStep::Quit
        ));
        let notes = observed
            .try_iter()
            .filter_map(|event| {
                if let HostEvent::Row(TranscriptRow::Notice(
                    plakous_host_protocol::views::transcript::NoticeRow { text: note, .. },
                )) = event
                {
                    Some(note)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            notes
                .iter()
                .filter(|note| *note == "waiting for c1")
                .count(),
            1
        );
        assert!(
            notes
                .iter()
                .any(|note| note == "plakd: run stopped at timeout; interrupted c1")
        );
        assert_eq!(host.role.config.session.root_turn_count, 0);
        assert!(
            runtime
                .read(|tree| tree.nodes()["c1"].status
                    == crate::hosted::agent_tree_protocol::NodeStatus::Interrupted)
                .unwrap()
        );
    });
}

#[test]
fn run_sigint_while_waiting_keeps_the_last_answer_and_interrupts() {
    with_host(0, |host, _, actions, _| {
        let mut state = completed_run(25);
        actions.send(UserAction::Interrupt).unwrap();
        assert!(matches!(
            host.block(async |host| host.next_run_prompt(&mut state).await)
                .unwrap(),
            HostStep::Quit
        ));
        assert_eq!(
            state.result.unwrap().unwrap(),
            crate::hosted::runtime::OneShotOutcome::Interrupted {
                assistant: "first answer".into()
            }
        );
    });
}

#[test]
fn run_bounds_and_interrupt_join_a_real_child_and_allow_reopen() {
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
        OpenSessionRequest, SessionBackend, SessionOperationId,
    };
    use plakous_offline_crash_harness::protocol::CrashBoundary;
    use plakous_offline_crash_harness::{BoundaryController, scripted_runtime_binding};
    for stop in ["max-turns", "timeout", "sigint"] {
        with_configured_fixture(
            0,
            false,
            |config, _| {
                let injection = crate::hosted::runtime::test_kit::scripted(config);
                config.runtime_factory = Arc::new(crate::hosted::runtime::ScriptedRuntimeFactory {
                    runtime: injection.runtime.clone(),
                    rebind_target: injection.rebind_target.clone(),
                    observe: injection.observe.clone(),
                    child_runtime: Some(Arc::new(|_, path, _| {
                        let workspace = std::path::Path::new(path);
                        let controller = BoundaryController::quiet_from_evidence_path(
                            CrashBoundary::None,
                            workspace.join("run-child-evidence.jsonl"),
                        )
                        .unwrap();
                        let plan = Arc::new(serde_json::from_value(serde_json::json!({"version": 1, "steps": [{"stream": [{"text": "child working"}, {"stall": 60_000}]}]})).unwrap());
                        scripted_runtime_binding(workspace, controller, plan)
                            .map_err(|error| error.to_string())
                    })),
                    profile_route: None,
                    rebind_builds: std::sync::Mutex::new(Vec::new()),
                });
            },
            |host, runtime, controls, _| {
                let child = runtime
                    .mutate_then_emit(false, |tree| {
                        Ok(tree
                            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                            .unwrap()
                            .agent_id)
                    })
                    .block()
                    .unwrap();
                let path = runtime
                    .read(|tree| tree.node(&child).unwrap().path.clone())
                    .unwrap();
                let factory = crate::hosted::runtime::test_kit::scripted(&host.role.config)
                    .child_runtime
                    .as_ref()
                    .unwrap();
                let sessions = Arc::new(
                    AgentSessions::new(
                        SessionBackend::sqlite(path.join("run-child.sqlite3")).unwrap(),
                    )
                    .unwrap(),
                );
                let binding = factory(
                    &child,
                    path.to_str().unwrap(),
                    &crate::hosted::agent::ProductStateRoots::with_doubles(
                        path.clone(),
                        path.join("state"),
                    ),
                )
                .unwrap();
                let CreateSessionOutcome::Created { session, .. } = host
                    .role
                    .executor
                    .block_on(sessions.create(CreateSessionRequest::new(
                        SessionOperationId::new("run-child:create").unwrap(),
                        binding,
                    )))
                    .unwrap()
                    .unwrap()
                else {
                    panic!("created child required")
                };
                let agent = session.agent().clone();
                let submission = host
                    .role
                    .executor
                    .block_on(agent.start_instruction(
                        plakous::agent::CommandId::new("run-child:start").unwrap(),
                        "work",
                    ))
                    .unwrap()
                    .unwrap();
                let turn_id = submission.acknowledgement().turn_id().unwrap();
                let turn = submission.turn().unwrap();
                let result = submission.result().unwrap().clone();
                runtime
                    .mutate_then_emit(false, {
                        let (child, locator, turn_id) =
                            (child.clone(), session.locator().to_string(), turn_id);
                        move |tree| {
                            tree.bind_session_locator(&child, locator).unwrap();
                            tree.bind_attempt_turn(&child, turn_id.to_string()).unwrap();
                            tree.set_active_turn(&child, true).unwrap();
                            Ok(())
                        }
                    })
                    .block()
                    .unwrap();
                let attached = crate::hosted::agent::AttachedCodingSession::opened_for_host_tests(
                    sessions.clone(),
                    session,
                );
                assert!(
                    host.role
                        .executor
                        .block_on(async {
                            runtime
                                .try_occupy_live(
                                    child.clone(),
                                    Box::new(crate::hosted::agent::live::ChildActorHandle::new(
                                        &crate::hosted::TaskSet::new(),
                                        attached,
                                        turn_id,
                                        turn.control(),
                                    )),
                                )
                                .await
                        })
                        .unwrap()
                        .is_ok()
                );
                let mut state = completed_run(if stop == "max-turns" { 1 } else { 25 });
                if stop == "timeout" {
                    state
                        .run
                        .as_ref()
                        .unwrap()
                        .timed_out
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if stop == "sigint" {
                    controls.send(UserAction::Interrupt).unwrap();
                }
                assert!(matches!(
                    host.block(async |host| host.next_run_prompt(&mut state).await)
                        .unwrap(),
                    HostStep::Quit
                ));
                assert!(
                    host.role
                        .executor
                        .block_on(async { runtime.live.lock().await.is_empty() })
                        .unwrap(),
                    "{stop} left a live child owner"
                );
                let terminal = host
                    .role
                    .executor
                    .block_on(result.result())
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    terminal.outcome(),
                    plakous::agent::TurnResultOutcome::Cancelled(_)
                ));
                let locator = runtime
                    .read(|tree| {
                        assert_eq!(
                            tree.node(&child).unwrap().status,
                            crate::hosted::agent_tree_protocol::NodeStatus::Interrupted
                        );
                        tree.node(&child).unwrap().session_locator.clone().unwrap()
                    })
                    .unwrap()
                    .parse()
                    .unwrap();
                let workspace = path.clone();
                let resumed_binding = scripted_runtime_binding(&workspace, BoundaryController::quiet_from_evidence_path(CrashBoundary::None, workspace.join("resume-evidence.jsonl")).unwrap(), Arc::new(serde_json::from_value(serde_json::json!({"version": 1, "steps": [{"output": {"text": "resumed child"}}]})).unwrap())).unwrap();
                let OpenSessionOutcome::Opened { session, .. } = host
                    .role
                    .executor
                    .block_on(sessions.open(OpenSessionRequest::new(
                        SessionOperationId::new("run-child:resume").unwrap(),
                        locator,
                        resumed_binding,
                    )))
                    .unwrap()
                    .unwrap()
                else {
                    panic!("resumable child required")
                };
                let resumed = host
                    .role
                    .executor
                    .block_on(async {
                        session
                            .agent()
                            .prompt("continue")
                            .await
                            .unwrap()
                            .result()
                            .await
                            .unwrap()
                    })
                    .unwrap();
                assert!(matches!(
                    resumed.outcome(),
                    plakous::agent::TurnResultOutcome::Completed(_)
                ));
                host.role
                    .executor
                    .block_on(session.release())
                    .unwrap()
                    .unwrap();
            },
        );
    }
}

pub(super) fn with_host(
    results: usize,
    test: impl FnOnce(
        &mut RootActor<'_, TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        &UserActionSender<TestExtension>,
        &HostEventReceiver<TestExtension>,
    ),
) {
    with_fixture(results, false, test);
}

fn with_fixture(
    results: usize,
    overflow: bool,
    test: impl FnOnce(
        &mut RootActor<'_, TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        &UserActionSender<TestExtension>,
        &HostEventReceiver<TestExtension>,
    ),
) {
    with_configured_fixture(results, overflow, |_, _| {}, test);
}

fn with_configured_fixture(
    results: usize,
    overflow: bool,
    configure: impl FnOnce(
        &mut crate::hosted::runtime::HostConfig<TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    ),
    test: impl FnOnce(
        &mut RootActor<'_, TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        &UserActionSender<TestExtension>,
        &HostEventReceiver<TestExtension>,
    ),
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, _) = if overflow {
        crate::hosted::runtime::test_support::overflow_injected_attached_host(
            dir.path(),
            plakous::subscriptions::NativeProvider::Xai,
        )
    } else {
        fresh_injected_attached_host(dir.path())
    };
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        &config.session.id,
        "root",
        "owner",
        config.session.workspace_root.clone(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    for _ in 0..results {
        let child = tree
            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
            .unwrap();
        tree.submit_result(
            &child.agent_id,
            &SubmitResultRequest {
                turn_token: 1,
                output_json: r#"{"ok":true}"#.into(),
            },
            None,
        )
        .unwrap();
        tree.record_turn_completed(&child.agent_id).unwrap();
    }
    tree.settle_for_test();
    let runtime =
        crate::hosted::topology_runtime::insert_root(config.session.id.clone(), tree, None)
            .block()
            .unwrap();
    configure(&mut config, &runtime);
    let (actions, receiver) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (events, observed) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(events),
        None,
    )
    .unwrap();
    observed.try_iter().for_each(drop);
    test(&mut host, &runtime, &actions, &observed);
    host.block(async |host| host.release().await).unwrap();
}

fn take_prompt(step: HostStep) -> (String, Option<SessionQueueItem>, bool) {
    let HostStep::Prompt {
        text,
        queued_delivery,
        user_echoed,
    } = step
    else {
        panic!("expected a wake prompt")
    };
    (text, queued_delivery, user_echoed)
}

struct CutAfterWait {
    runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    database: std::path::PathBuf,
    armed: std::sync::atomic::AtomicBool,
}
impl plakous::model::Clock for CutAfterWait {
    fn now(&self) -> plakous::model::Timestamp {
        if self
            .runtime
            .read(|tree| tree.pending_mail("root").is_empty())
            .unwrap()
            && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            // Refuse every publication after the wait side effect so
            // recovery sees the same durable head as a process cut.
            rusqlite::Connection::open(&self.database)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER cut_wait_publication BEFORE INSERT ON checkpoints
                     BEGIN SELECT RAISE(FAIL, 'publication cut after wait'); END;",
                )
                .unwrap();
        }
        plakous::model::Timestamp::new(10, 0).unwrap()
    }
}

fn configure_uncommitted_wait(
    config: &mut crate::hosted::runtime::HostConfig<TestExtension>,
    runtime: &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
) {
    use plakous_offline_crash_harness::{
        BoundaryController, scripted_topology_runtime_binding_with_clock,
    };
    let mut tools = crate::hosted::agent_tree_tools::topology_tool_registrations_on(
        runtime.driver().clone(),
        "root",
        crate::hosted::agent_tree_tools::TopologyHostPorts::default(),
    )
    .unwrap();
    tools.retain(|tool| tool.name().as_str() == "wait_agent");
    let script = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "steps": [{
                "output": {"tool": {
                    "name": "wait_agent", "arguments": {"agent_ids": ["c1"], "timeout_ms": 1}
                }},
                "finish": "tool_calls"
            }]
        }))
        .unwrap(),
    );
    let controller = BoundaryController::quiet_from_evidence_path(
        plakous_offline_crash_harness::protocol::CrashBoundary::None,
        config.cwd.join("wait-cut-evidence.jsonl"),
    )
    .unwrap();
    let clock: Arc<dyn plakous::model::Clock> = Arc::new(CutAfterWait {
        runtime: Arc::clone(runtime),
        database: config.product_home.join("runtime.sqlite3"),
        armed: std::sync::atomic::AtomicBool::new(true),
    });
    let workspace = config.cwd.clone();
    let cursor = Arc::new(std::sync::atomic::AtomicU64::new(0));
    crate::hosted::runtime::test_kit::scripted_mut(config).runtime = Arc::new(move |_| {
        scripted_topology_runtime_binding_with_clock(
            &workspace,
            controller.clone(),
            &script,
            Arc::clone(&cursor),
            tools.clone(),
            Arc::clone(&clock),
        )
        .map_err(|error| error.to_string())
    });
}

fn configure_fanout_wait(
    config: &mut crate::hosted::runtime::HostConfig<TestExtension>,
    runtime: &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
) {
    // A full fan-out (the direct child budget) of settled children whose
    // results are each a few hundred bytes.
    let mut request = SpawnAgentRequest::test_review();
    request.output_schema_json = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"summary":{"type":"string"}},"required":["summary"],"additionalProperties":false}"#.into();
    runtime
        .mutate_then_emit(false, {
            let request = request.clone();
            move |tree| {
                for _ in 0..8 {
                    let child = tree
                        .spawn_agent("root", &request, None)
                        .map_err(|error| error.message)?;
                    tree.submit_result(
                        &child.agent_id,
                        &SubmitResultRequest {
                            turn_token: 1,
                            output_json: format!(r#"{{"summary":"{}"}}"#, "done ".repeat(60)),
                        },
                        None,
                    )
                    .map_err(|error| error.message)?;
                    tree.record_turn_completed(&child.agent_id)
                        .map_err(|error| error.message)?;
                }
                Ok(())
            }
        })
        .block()
        .unwrap();
    let agent_ids: Vec<String> = runtime
        .read(|tree| {
            tree.nodes()
                .keys()
                .filter(|id| **id != tree.root_agent_id)
                .cloned()
                .collect()
        })
        .unwrap();
    configure_wait(config, runtime, &agent_ids, 1_000);
}

fn configure_wait(
    config: &mut crate::hosted::runtime::HostConfig<TestExtension>,
    runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime,
    agent_ids: &[String],
    timeout_ms: u64,
) {
    use plakous_offline_crash_harness::{BoundaryController, scripted_topology_runtime_binding};
    let mut tools = crate::hosted::agent_tree_tools::topology_tool_registrations_on(
        runtime.driver().clone(),
        "root",
        crate::hosted::agent_tree_tools::TopologyHostPorts::default(),
    )
    .unwrap();
    tools.retain(|tool| tool.name().as_str() == "wait_agent");
    let script = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "steps": [
                {
                    "output": {"tool": {
                        "name": "wait_agent",
                        "arguments": {"agent_ids": agent_ids, "timeout_ms": timeout_ms}
                    }},
                    "finish": "tool_calls"
                },
                {"output": {"text": "all settled"}}
            ]
        }))
        .unwrap(),
    );
    let controller = BoundaryController::quiet_from_evidence_path(
        plakous_offline_crash_harness::protocol::CrashBoundary::None,
        config.cwd.join("fanout-wait-evidence.jsonl"),
    )
    .unwrap();
    let workspace = config.cwd.clone();
    let cursor = Arc::new(std::sync::atomic::AtomicU64::new(0));
    crate::hosted::runtime::test_kit::scripted_mut(config).runtime = Arc::new(move |_| {
        scripted_topology_runtime_binding(
            &workspace,
            controller.clone(),
            Arc::clone(&script),
            Arc::clone(&cursor),
            tools.clone(),
        )
        .map_err(|error| error.to_string())
    });
}

#[test]
fn a_root_waiting_on_a_child_has_no_periodic_passes_or_store_reads() {
    use crate::hosted::runtime::fault_store::{FaultStore, StoreCall, StoreFaults};
    use crate::hosted::runtime::turn_drive::wake_trace::PASSES;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Reads(Arc<AtomicUsize>);
    impl StoreFaults for Reads {
        fn before(
            &self,
            call: StoreCall,
            _: Option<&crate::hosted::sessions::SessionRecord>,
        ) -> Result<(), String> {
            if matches!(
                call,
                StoreCall::Load
                    | StoreCall::LoadIntents
                    | StoreCall::LoadViews
                    | StoreCall::LoadQueueHead
                    | StoreCall::LoadQueueCommands
            ) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    let reads = Reads(Arc::default());
    let child = std::cell::OnceCell::new();
    with_configured_fixture(
        0,
        false,
        |config, runtime| {
            let id = runtime
                .mutate_then_emit(false, |tree| {
                    tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                        .map(|child| child.agent_id)
                        .map_err(|error| error.message)
                })
                .block()
                .unwrap();
            configure_wait(config, runtime, std::slice::from_ref(&id), 30_000);
            child.set(id).unwrap();
            config.store = Arc::new(FaultStore::new(config.store.clone(), reads.clone()));
        },
        |host, runtime, actions, observed| {
            actions
                .send(UserAction::Prompt("wait for the child".into()))
                .unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            // Isolate the root port from unrelated requests or reads still
            // pending on the attachment's independent feed projector.
            host.block(async |host| {
                if let Some(live) = host.role.live.as_mut() {
                    live.drain_ticks().await;
                }
            });
            host.role.live = None;
            let clock = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            clock.block_on(async {
                let passes = std::rc::Rc::new(Cell::new(0));
                let mut drive = Box::pin(PASSES.scope(passes.clone(), async {
                    host.run_prompt(text, item, echoed, None).await
                }));
                let ready_by = Instant::now() + Duration::from_secs(15);
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut drive => panic!("the root must still be waiting"),
                        () = tokio::task::yield_now() => {},
                    }
                    if observed.try_iter().any(|event| {
                        matches!(
                            event,
                            HostEvent::ToolLine { name, state, .. }
                                if name == "wait_agent" && state == "running"
                        )
                    }) {
                        break;
                    }
                    assert!(Instant::now() < ready_by, "wait did not start");
                }
                let before_passes = passes.get();
                let before_reads = reads.0.load(Ordering::Relaxed);
                tokio::time::pause();
                for _ in 0..20 {
                    tokio::time::advance(Duration::from_millis(25)).await;
                    tokio::select! {
                        biased;
                        _ = &mut drive => panic!("the wait completed with no child result"),
                        () = tokio::task::yield_now() => {},
                    }
                }
                assert_eq!(
                    passes.get() - before_passes,
                    0,
                    "timer woke the waiting root"
                );
                assert_eq!(reads.0.load(Ordering::Relaxed) - before_reads, 0);
                tokio::time::resume();
                let id = child.get().unwrap().clone();
                runtime
                    .mutate_then_emit(false, move |tree| {
                        tree.submit_result(
                            &id,
                            &SubmitResultRequest {
                                turn_token: 1,
                                output_json: r#"{"ok":true}"#.into(),
                            },
                            None,
                        )
                        .map_err(|error| error.message)?;
                        tree.record_turn_completed(&id)
                            .map_err(|error| error.message)
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(15), drive)
                    .await
                    .unwrap()
                    .unwrap();
            });
            assert!(observed.try_iter().any(|event| matches!(
                event, HostEvent::AssistantDelta(text) if text == "all settled"
            )));
        },
    );
}

/// A `wait_agent` over a full fan-out of settled agents (the direct
/// child budget, eight) returns more than the bounded observation preview
/// holds, yet its wait facts (what woke it, the settled agent) reach the
/// live tool line and the persisted row alike: the host reads them from
/// the whole result its tool left, not from the preview.
#[test]
fn a_fanout_wait_keeps_its_wait_facts_live_and_restored() {
    with_configured_fixture(
        0,
        false,
        configure_fanout_wait,
        |host, runtime, actions, observed| {
            actions
                .send(UserAction::Prompt("wait for every child".into()))
                .unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            // The committed root turn retired its await receipt.
            assert_eq!(
                runtime
                    .read(|tree| tree.retained_wait_receipts(&tree.root_agent_id))
                    .unwrap(),
                [] as [String; 0]
            );
            let live = observed
                .try_iter()
                .filter_map(|event| match event {
                    HostEvent::ToolLine {
                        name, state, wait, ..
                    } if name == "wait_agent" && state != "running" => wait,
                    _ => None,
                })
                .last()
                .expect("a settled wait_agent line with wait facts");
            assert!(live.woke_by.is_some(), "{live:?}");
            assert!(live.settled_agent.is_some(), "{live:?}");
            assert!(live.timeout_ms.is_some(), "{live:?}");
            host.block(async |host| host.project_now().await);
            let restored = host
                .role
                .config
                .store
                .load(&host.role.config.session.id)
                .unwrap();
            let persisted = restored
                .transcript
                .iter()
                .find_map(|row| row.as_tool().filter(|tool| tool.name == "wait_agent"))
                .and_then(|tool| tool.wait.clone())
                .expect("the persisted wait row carries its facts");
            // The persisted wait time is the effect's committed dispatch
            // and settle stamps (spec 02 §2.6), not the live measurement.
            assert_eq!(
                (
                    persisted.timeout_ms,
                    &persisted.woke_by,
                    &persisted.settled_agent
                ),
                (live.timeout_ms, &live.woke_by, &live.settled_agent)
            );
            assert!(persisted.waited_ms.is_some());
            let whole = host
                .opened
                .agent()
                .unwrap()
                .conversation()
                .items()
                .iter()
                .flat_map(plakous::model::ConversationItem::blocks)
                .find_map(|block| match block {
                    plakous::model::ContentBlock::ToolResult(result) => {
                        result.parts().iter().find_map(|part| match part {
                            plakous::model::ToolResultPart::Text(text)
                                if text.text().contains("woke_by") =>
                            {
                                Some(text.text().len())
                            }
                            _ => None,
                        })
                    }
                    _ => None,
                })
                .unwrap();
            assert!(
                whole > 2 * 1024,
                "the wait result ({whole} bytes) must outgrow the 2 KiB preview"
            );
        },
    );
}

fn assert_wait_is_unread(
    host: &RootActor<'_, TestExtension>,
    runtime: &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
) {
    let report = host.opened.agent().unwrap().abandoned_turn().unwrap();
    assert_eq!(
        report
            .uncommitted_tool_calls()
            .iter()
            .filter(|(_, name)| name.as_str() == "wait_agent")
            .count(),
        1
    );
    let wait_id = report
        .uncommitted_tool_calls()
        .iter()
        .find(|(_, name)| name.as_str() == "wait_agent")
        .unwrap()
        .0;
    assert!(
        host.opened
            .agent()
            .unwrap()
            .conversation()
            .items()
            .iter()
            .all(|item| {
                item.blocks().iter().all(|block| {
                    !matches!(
                        block, plakous::model::ContentBlock::ToolResult(result)
                            if result.call_id() == wait_id
                    )
                })
            })
    );
    assert_eq!(
        runtime
            .read(|tree| tree.pending_mail("root").len())
            .unwrap(),
        1
    );
    assert!(
        runtime
            .read(|tree| tree.retained_wait_receipts("root").is_empty())
            .unwrap()
    );
    assert!(
        runtime
            .read(|tree| tree
                .messages()
                .values()
                .all(|mail| mail.durable == MailDurableState::Accepted))
            .unwrap()
    );
    // Repeating settlement is harmless and does not consume the mail.
    host.role
        .executor
        .block_on(super::super::super::result_mail::settle_waits(
            &host.role.config.topology_rows(),
            &host.role.config.session,
            &host.opened,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime
            .read(|tree| tree.pending_mail("root").len())
            .unwrap(),
        1
    );
}

#[test]
fn abandoned_uncommitted_wait_returns_its_acknowledged_mail_to_unread() {
    for in_place in [false, true] {
        with_configured_fixture(
            1,
            false,
            configure_uncommitted_wait,
            |host, runtime, _, _| {
                host.role
                    .executor
                    .block_on(async {
                        let turn = host
                            .opened
                            .agent()
                            .unwrap()
                            .start(
                                plakous::agent::CommandId::new("test:uncommitted-wait").unwrap(),
                                "wait before the actor is interrupted",
                            )
                            .await
                            .unwrap()
                            .into_turn()
                            .unwrap();
                        let result = turn.result().await.unwrap();
                        assert!(
                            matches!(
                                result.outcome(),
                                plakous::agent::TurnResultOutcome::RecoveryRequired(_)
                            ),
                            "unexpected cut result: {:?}",
                            result.outcome()
                        );
                    })
                    .unwrap();
                assert!(
                    runtime
                        .read(|tree| tree.pending_mail("root").is_empty())
                        .unwrap(),
                    "wait operations: {:?}",
                    runtime.read(|tree| tree.operations().clone()).unwrap()
                );
                rusqlite::Connection::open(host.role.config.product_home.join("runtime.sqlite3"))
                    .unwrap()
                    .execute_batch("DROP TRIGGER cut_wait_publication")
                    .unwrap();
                if in_place {
                    host.block(async |host| host.reopen_in_place().await)
                        .unwrap()
                        .abandoned
                        .unwrap();
                    assert_wait_is_unread(host, runtime);
                } else {
                    host.role
                        .config
                        .session
                        .bind_plakous_locator(host.opened.locator())
                        .unwrap();
                    host.role
                        .config
                        .store
                        .save(&mut host.role.config.session)
                        .unwrap();
                    reopen_at_cut(host, |reopened| assert_wait_is_unread(reopened, runtime));
                }
            },
        );
    }
}

/// The crash window of spec 03 section 4.4: a process loss after the
/// canonical abandonment was published but before the tree's settlement
/// was saved. The next open sees no abandonment, yet the receipt's call is
/// absent from committed history, so its mail still returns to unread.
#[test]
fn a_loss_between_canonical_abandonment_and_tree_settlement_still_restores_mail() {
    with_configured_fixture(
        1,
        false,
        configure_uncommitted_wait,
        |host, runtime, _, _| {
            host.role
                .executor
                .block_on(async {
                    let turn = host
                        .opened
                        .agent()
                        .unwrap()
                        .start(
                            plakous::agent::CommandId::new("test:lost-settlement").unwrap(),
                            "wait before the actor is interrupted",
                        )
                        .await
                        .unwrap()
                        .into_turn()
                        .unwrap();
                    turn.result().await.unwrap();
                })
                .unwrap();
            rusqlite::Connection::open(host.role.config.product_home.join("runtime.sqlite3"))
                .unwrap()
                .execute_batch("DROP TRIGGER cut_wait_publication")
                .unwrap();
            let before = runtime.read(Clone::clone).unwrap();
            assert_eq!(
                before.pending_mail("root"),
                [] as [crate::orchestration::tree::MailRecord; 0]
            );
            assert_eq!(before.retained_wait_receipts("root").len(), 1);
            host.role
                .config
                .session
                .bind_plakous_locator(host.opened.locator())
                .unwrap();
            host.role
                .config
                .store
                .save(&mut host.role.config.session)
                .unwrap();
            reopen_at_cut(host, |reopened| assert_wait_is_unread(reopened, runtime));
            // The settled tree save is lost: the store goes back to the
            // tree as it was before that open, over its current revision.
            runtime
                .mutate_then_emit(false, {
                    let before = before.clone();
                    move |tree| {
                        let revision = tree.stored_revision;
                        *tree = before.clone();
                        tree.stored_revision = revision;
                        Ok(())
                    }
                })
                .block()
                .unwrap();
            assert!(
                runtime
                    .read(|tree| tree.pending_mail("root").is_empty())
                    .unwrap()
            );
            reopen_at_cut(host, |reopened| {
                assert!(reopened.opened.agent().unwrap().abandoned_turn().is_none());
                let (pending, retained) = runtime
                    .read(|tree| {
                        (
                            tree.pending_mail("root").len(),
                            tree.retained_wait_receipts("root").len(),
                        )
                    })
                    .unwrap();
                assert_eq!((pending, retained), (1, 0));
            });
        },
    );
}

/// Root admission acknowledges the mail a prompt carries before its turn
/// runs, so a prompt its turn withholds at the context limit must not
/// carry mail. A scheduled pass with nothing eligible (an empty
/// conversation) sends an over-window prompt to its turn; that prompt goes
/// without the mail, which stays unread and rides the next prompt that
/// fits.
#[test]
fn a_withheld_over_window_prompt_leaves_child_mail_unread() {
    with_scripted_mail_fixture(
        1,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [{"output": {"text": "answered"}}]
        }),
        |host, runtime, _, observed| {
            let pending = || {
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap()
            };
            assert_eq!(pending(), 1);
            observed.try_iter().for_each(drop);

            // Prompts reach a turn through the queue, which is what a
            // scheduled pass measures.
            let send = |host: &mut RootActor<'_, TestExtension>, text: String| {
                let item = host.role.config.session.enqueue_live(text.clone()).unwrap();
                host.role
                    .config
                    .store
                    .save(&mut host.role.config.session)
                    .unwrap();
                host.block(async |host| host.run_prompt(text, Some(item), false, None).await)
                    .unwrap();
            };
            send(host, "p".repeat(30_000));
            let events: Vec<_> = observed.try_iter().collect();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, HostEvent::DraftRestored(_))),
                "the over-window prompt is withheld: {events:?}"
            );
            assert_eq!(pending(), 1, "withheld prompt consumed child mail");
            assert!(
                submissions(host)
                    .iter()
                    .all(|intent| root_batch(host, intent).is_none())
            );

            send(host, "carry on".to_owned());
            assert_eq!(pending(), 0, "the next fitting prompt carries the mail");
            assert!(
                submissions(host)
                    .iter()
                    .any(|intent| root_batch(host, intent).is_some())
            );
        },
    );
}

/// The scripted fixture of
/// `a_withheld_over_window_prompt_leaves_child_mail_unread`, with a caller
/// script: `results` finished children, compaction enabled, and the
/// script driving both turns and compaction.
fn with_scripted_mail_fixture(
    results: usize,
    script: serde_json::Value,
    test: impl FnOnce(
        &mut RootActor<'_, TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        &UserActionSender<TestExtension>,
        &HostEventReceiver<TestExtension>,
    ),
) {
    use plakous_offline_crash_harness::script::ScriptPlan;
    let evidence_root = tempfile::tempdir().unwrap();
    let script: ScriptPlan = serde_json::from_value(script).unwrap();
    let script = Arc::new(script);
    with_configured_fixture(
        results,
        false,
        |config, _| {
            let controller =
                plakous_offline_crash_harness::BoundaryController::quiet_from_evidence_path(
                    plakous_offline_crash_harness::protocol::CrashBoundary::None,
                    evidence_root.path().join("evidence.jsonl"),
                )
                .unwrap();
            let workspace = config.cwd.clone();
            let cursor = Arc::new(std::sync::atomic::AtomicU64::new(1));
            let script = Arc::clone(&script);
            config.runtime_factory = Arc::new(crate::hosted::runtime::ScriptedRuntimeFactory {
                rebind_target: crate::hosted::runtime::test_kit::scripted(config)
                    .rebind_target
                    .clone(),
                runtime: Arc::new(move |role| {
                    if role == crate::hosted::runtime::RuntimeRole::Compact {
                        plakous_offline_crash_harness::scripted_compaction_runtime_binding(
                            &workspace,
                            controller.clone(),
                            &script,
                            None,
                            None,
                            Vec::new(),
                        )
                    } else {
                        plakous_offline_crash_harness::scripted_runtime_binding_with_cursor(
                            &workspace,
                            controller.clone(),
                            Arc::clone(&script),
                            Arc::clone(&cursor),
                        )
                    }
                    .map_err(|error| error.to_string())
                }),
                observe: Arc::new(|_, _| {}),
                child_runtime: None,
                profile_route: None,
                rebind_builds: std::sync::Mutex::new(Vec::new()),
            });
            config.compaction_enabled = true;
        },
        test,
    );
}

/// Queues a user prompt and runs it, as the drain does.
fn send_queued(host: &mut RootActor<'_, TestExtension>, text: String) {
    let item = host.role.config.session.enqueue_live(text.clone()).unwrap();
    host.role
        .config
        .store
        .save(&mut host.role.config.session)
        .unwrap();
    host.block(async |host| host.run_prompt(text, Some(item), false, None).await)
        .unwrap();
}

fn notice_texts(observed: &HostEventReceiver<TestExtension>) -> Vec<String> {
    observed
        .try_iter()
        .filter_map(|event| match event {
            HostEvent::Row(TranscriptRow::Notice(
                plakous_host_protocol::views::transcript::NoticeRow { text, .. },
            )) => Some(text),
            _ => None,
        })
        .collect()
}

/// A user prompt that fits, with five child findings that only together
/// with it overflow the window, and the bare prompt's text.
fn prompt_whose_mail_alone_overflows(
    host: &RootActor<'_, TestExtension>,
    runtime: &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
) -> String {
    let child = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map_err(|error| error.message)
        })
        .block()
        .unwrap();
    for index in 0..5 {
        runtime
            .mutate_then_emit(false, {
                let child = child.clone();
                move |tree| {
                    tree.send_agent_message(
                        &child.agent_id,
                        &SendAgentMessageRequest {
                            acknowledge_recovery: None,
                            refresh: None,
                            agent_id: "root".into(),
                            message: format!("{index}{}", "f".repeat(1_900)),
                            purpose: Some(MessagePurpose::Finding),
                            priority: None,
                            in_reply_to: None,
                            output_schema_json: None,
                        },
                        None,
                    )
                    .map_err(|error| error.message)
                }
            })
            .block()
            .unwrap();
    }
    let project = |text: &str| {
        host.role
            .executor
            .block_on(super::super::query_context(
                &host.opened,
                super::super::ContextQuery::WithPendingUserInput(text.to_owned().into()),
            ))
            .expect("the executor drives the call")
            .unwrap()
    };
    let fits = |text: &str| {
        project(text).disposition() == crate::hosted::context::ContextDisposition::Fits
    };
    // The longest bare prompt that fits.
    let (mut low, mut high) = (1usize, 40_000usize);
    assert!(fits("q") && !fits(&"q".repeat(high)));
    while high - low > 1 {
        let mid = low.midpoint(high);
        if fits(&"q".repeat(mid)) {
            low = mid;
        } else {
            high = mid;
        }
    }
    // Clear of the observation reserve, so the bare prompt needs no
    // compaction at all.
    let text = "q".repeat(low.saturating_sub(5_000));
    assert!(
        !project(&text).compaction_verdict().is_due(),
        "precondition: the bare prompt needs no compaction"
    );
    let (with_mail, batch) = super::super::super::result_mail::select(
        &host.role.config.topology_rows(),
        &host.role.config.session,
        &text,
        super::super::super::result_mail::LossNotice::WithMail,
    )
    .unwrap();
    assert_eq!(batch.map(|batch| batch.message_ids.len()), Some(5));
    assert!(!fits(&with_mail), "precondition: the mail batch overflows");
    text
}

/// A fitting prompt is never parked behind its own child-mail batch: the
/// scheduled pass measures the mail-bearing command, and when no fold
/// makes room for the batch the prompt is sent bare and the batch stays
/// unread (review E6b-2).
#[test]
fn a_fitting_prompt_is_sent_without_mail_that_alone_overflows() {
    with_scripted_mail_fixture(
        0,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [{"output": {"text": "answered"}}]
        }),
        |host, runtime, _, observed| {
            let pending = || {
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap()
            };
            let text = prompt_whose_mail_alone_overflows(host, runtime);
            assert_eq!(pending(), 5);
            observed.try_iter().for_each(drop);
            send_queued(host, text);
            let notes = notice_texts(observed);
            assert!(
                !notes
                    .iter()
                    .any(|note| note.contains("prompt remains queued")
                        || note.contains("successor still meets")
                        || note.contains("drain is paused")),
                "a fitting prompt parked behind its own mail: {notes:?}"
            );
            assert_eq!(
                host.role.config.session.queue_drain_state,
                QueueDrainState::LiveAutoDrain
            );
            assert!(host.role.config.session.pending_queue.is_empty(), "it ran");
            assert!(
                submissions(host)
                    .iter()
                    .all(|intent| root_batch(host, intent).is_none())
            );
            assert_eq!(pending(), 5, "the mail stays unread");
        },
    );
}

/// With compaction disabled the same prompt is sent bare too, instead of
/// parking as an overflow.
#[test]
fn a_fitting_prompt_is_sent_without_overflowing_mail_when_compaction_is_disabled() {
    with_scripted_mail_fixture(
        0,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [{"output": {"text": "answered"}}]
        }),
        |host, runtime, _, observed| {
            host.role.config.compaction_enabled = false;
            let text = prompt_whose_mail_alone_overflows(host, runtime);
            observed.try_iter().for_each(drop);
            send_queued(host, text);
            let notes = notice_texts(observed);
            assert!(
                !notes.iter().any(|note| note.contains("disabled")),
                "{notes:?}"
            );
            assert_eq!(
                host.role.config.session.queue_drain_state,
                QueueDrainState::LiveAutoDrain
            );
            assert!(host.role.config.session.pending_queue.is_empty(), "it ran");
            assert_eq!(
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap(),
                5
            );
        },
    );
}

/// The prompt and its mail fit by local measure, but the provider refuses
/// the request as over its window, overflow recovery has nothing to fold
/// and the turn withholds the prompt. Admission had acknowledged the
/// batch; the model never saw it, so it returns to unread, the next
/// prompt carries it exactly once, and nothing selects it again.
#[test]
fn a_withheld_prompt_returns_its_acknowledged_child_mail_once() {
    with_scripted_mail_fixture(
        1,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [
                {"fault": {"at": "pre_stream", "kind": "context_overflow"}},
                {"output": {"text": "answered"}}
            ]
        }),
        |host, runtime, _, observed| {
            let pending = || {
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap()
            };
            assert_eq!(pending(), 1);
            observed.try_iter().for_each(drop);
            send_queued(host, "carry on".to_owned());
            let events: Vec<_> = observed.try_iter().collect();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, HostEvent::DraftRestored(_))),
                "precondition: the prompt is withheld: {events:?}"
            );
            let withheld = submissions(host).last().unwrap().clone();
            assert!(root_batch(host, &withheld).is_some());
            assert_eq!(pending(), 1, "the withheld prompt's mail is unread again");
            assert!(
                runtime
                    .read(|tree| tree.admitted_mail_returned(&withheld.command_id))
                    .unwrap()
            );
            // Reconciling the withheld admission leaves it unread.
            host.block(async |host| host.project_now().await);
            assert_eq!(pending(), 1);

            send_queued(host, "carry on again".to_owned());
            assert_eq!(pending(), 0, "the next prompt carries it");
            let carried = submissions(host).last().unwrap().clone().clone();
            assert_ne!(carried.command_id, withheld.command_id);
            assert_eq!(
                root_batch(host, &carried).unwrap().message_ids,
                root_batch(host, &withheld).unwrap().message_ids
            );
            assert!(accepted(host, &carried));
            assert!(
                !runtime
                    .read(|tree| tree.admitted_mail_returned(&withheld.command_id))
                    .unwrap(),
                "acknowledging the carrying admission retires the returned receipt"
            );

            send_queued(host, "and once more".to_owned());
            let last = submissions(host).last().unwrap().clone();
            assert!(root_batch(host, &last).is_none(), "never delivered twice");
            assert_eq!(pending(), 0);
        },
    );
}

/// A wake withheld the same way returns its batch too, and the next
/// admission carries it.
#[test]
fn a_withheld_wake_returns_its_acknowledged_child_mail() {
    with_scripted_mail_fixture(
        1,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [
                {"fault": {"at": "pre_stream", "kind": "context_overflow"}},
                {"output": {"text": "answered"}}
            ]
        }),
        |host, runtime, _, _| {
            let pending = || {
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap()
            };
            assert_eq!(pending(), 1);
            let now = Instant::now();
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap();
            let HostStep::Prompt {
                text,
                queued_delivery,
                user_echoed,
            } = host
                .block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap()
            else {
                panic!("the result wakes the root");
            };
            host.block(async |host| {
                host.run_prompt(text, queued_delivery, user_echoed, None)
                    .await
            })
            .unwrap();
            let wake = submissions(host).last().unwrap().clone();
            assert!(root_batch(host, &wake).is_some());
            assert_eq!(pending(), 1, "the withheld wake's mail is unread again");
            send_queued(host, "carry on".to_owned());
            assert_eq!(pending(), 0);
            let carried = submissions(host).last().unwrap().clone();
            assert_eq!(
                root_batch(host, &carried).unwrap().message_ids,
                root_batch(host, &wake).unwrap().message_ids
            );
        },
    );
}

/// A wake the provider refuses as over the window pauses auto-continue
/// as a failed wake preflight does: its returned batch waits for the
/// next operator prompt instead of waking the root again every quiet
/// window, and the host's wake text never lands in the composer.
#[test]
fn a_withheld_wake_does_not_wake_again_on_its_returned_batch() {
    with_scripted_mail_fixture(
        1,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [
                {"fault": {"at": "pre_stream", "kind": "context_overflow"}}
            ]
        }),
        |host, runtime, _, observed| {
            let pending = || {
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap()
            };
            assert_eq!(pending(), 1);
            let mut now = Instant::now();
            let mut wakes = 0;
            for _ in 0..4 {
                host.block(async |host| host.child_wake_prompt(now).await)
                    .unwrap();
                now += QUIET_WINDOW;
                if let HostStep::Prompt {
                    text,
                    queued_delivery,
                    user_echoed,
                } = host
                    .block(async |host| host.child_wake_prompt(now).await)
                    .unwrap()
                {
                    wakes += 1;
                    host.block(async |host| {
                        host.run_prompt(text, queued_delivery, user_echoed, None)
                            .await
                    })
                    .unwrap();
                    assert_eq!(pending(), 1, "the withheld wake's mail is unread again");
                }
                now += QUIET_WINDOW;
            }
            assert_eq!(
                wakes, 1,
                "a withheld wake re-woke on its own returned batch {wakes} times"
            );
            let persisted = host
                .role
                .config
                .store
                .load(&host.role.config.session.id)
                .unwrap();
            assert!(persisted.child_wake_suppressed);
            let pause_lines = host
                .role
                .config
                .session
                .transcript
                .rows()
                .iter()
                .filter(|(row, _)| {
                    matches!(
                        row,
                        TranscriptRow::Notice(notice)
                            if notice.scope == NoticeScope::Tree
                                && notice.tone == crate::hosted::sessions::NoticeTone::Warning
                                && notice.text
                                    == super::super::pending::AUTO_CONTINUE_PAUSE_TEXT
                    )
                })
                .count();
            assert_eq!(
                pause_lines, 1,
                "a withheld wake tells the operator auto-continue is paused"
            );
            assert!(
                !observed
                    .try_iter()
                    .any(|event| matches!(event, HostEvent::DraftRestored(_))),
                "the host's wake prompt is not the operator's draft"
            );
        },
    );
}

#[test]
fn idle_results_coalesce_and_admit_one_harness_turn_with_exact_journal() {
    with_host(2, |host, runtime, _, observed| {
        let now = Instant::now();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(matches!(
            host.block(async |host| host
                .child_wake_prompt(now + Duration::from_millis(1999))
                .await)
                .unwrap(),
            HostStep::Continue
        ));
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
        );
        assert!(is_wake_delivery(
            &host.role.config.session,
            item.as_ref().unwrap()
        ));
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        let published = observed.try_iter().collect::<Vec<_>>();
        // A wake leaves no transcript row: neither published nor persisted.
        assert!(
            !published
                .iter()
                .any(|event| matches!(event, HostEvent::Row(TranscriptRow::AutoContinue(_)))),
            "{published:?}"
        );
        assert_eq!(host.role.config.session.root_turn_count, 1);
        let intents = submissions(host);
        assert_eq!(intents.len(), 1);
        assert_eq!(root_batch(host, &intents[0]).unwrap().message_ids.len(), 2);
        assert!(accepted(host, &intents[0]));
        assert_eq!(host.role.config.session.prompt_history, [] as [String; 0]);
        assert!(
            !host
                .role
                .config
                .session
                .transcript
                .iter()
                .any(|line| matches!(line, TranscriptRow::AutoContinue(_)))
        );
        assert!(
            !published
                .iter()
                .any(|event| matches!(event, HostEvent::UserMessage { .. }))
        );
        assert!(
            runtime
                .read(|tree| tree.pending_mail("root").is_empty())
                .unwrap()
        );
        let locator = host.opened.locator();
        let sessions = host.role.config.state_roots.runtime_sessions().unwrap();
        let history = host
            .role
            .executor
            .block_on(
                sessions.history_page(plakous::sessions::SessionHistoryPageRequest::new(
                    locator,
                    locator.checkpoint_id(),
                    plakous::sessions::SessionHistoryVisibility::Content,
                    plakous::sessions::SESSION_HISTORY_VISIBILITY_REVISION,
                    plakous::sessions::SessionHistoryDirection::Forward,
                    128,
                    64 * 1024,
                    None,
                )),
            )
            .unwrap()
            .unwrap();
        let plakous::sessions::SessionHistoryPageOutcome::Page { items, .. } = history else {
            panic!("expected exact canonical history")
        };
        assert!(
            items
                .iter()
                .any(plakous::sessions::SessionHistoryItem::is_harness_authored)
        );
        // Reloading the committed record and reconciling cannot re-select this batch.
        host.role.config.session = host
            .role
            .config
            .store
            .load(&host.role.config.session.id)
            .unwrap();
        host.role.child_wake = RootWake::default();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 2).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 3).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(
            runtime
                .read(|tree| tree
                    .messages()
                    .values()
                    .all(|mail| mail.durable == MailDurableState::Acknowledged))
                .unwrap()
        );
    });
}

/// A withheld wake whose acceptance the product never recorded reopens
/// through stale-head duplicate reconciliation. The duplicate's withheld
/// terminal returns the batch to unread there too, and auto-continue
/// pauses until the next prompt.
#[test]
fn a_withheld_wake_reconciled_as_a_duplicate_on_open_returns_its_mail() {
    with_scripted_mail_fixture(
        1,
        serde_json::json!({
            "version": plakous_offline_crash_harness::script::SCRIPT_VERSION,
            "maximum_projected_input": 20_000,
            "content_sensitive_projection": true,
            "repeat_last_step": true,
            "steps": [
                {"fault": {"at": "pre_stream", "kind": "context_overflow"}}
            ]
        }),
        |host, runtime, _, _| {
            let now = Instant::now();
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap();
            let _ = take_prompt(
                host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                    .unwrap(),
            );
            let intent = submissions(host)[0].clone();
            host.role
                .executor
                .block_on(async {
                    let submission = host
                        .opened
                        .agent()
                        .unwrap()
                        .start_instruction(
                            plakous::agent::CommandId::new(&intent.command_id).unwrap(),
                            intent.canonical_command.clone(),
                        )
                        .await
                        .unwrap();
                    submission.into_turn().unwrap().result().await.unwrap();
                })
                .unwrap();

            host.role
                .config
                .store
                .save(&mut host.role.config.session)
                .unwrap();
            reopen_at_cut(host, |reopened| {
                assert!(accepted(reopened, &submissions(reopened)[0]));
                assert_eq!(
                    runtime
                        .read(|tree| tree.pending_mail("root").len())
                        .unwrap(),
                    1,
                    "the withheld duplicate's mail is unread again"
                );
                let persisted = reopened
                    .role
                    .config
                    .store
                    .load(&reopened.role.config.session.id)
                    .unwrap();
                assert!(persisted.child_wake_suppressed);
            });
        },
    );
}

fn reopen_at_cut(
    host: &mut RootActor<'_, TestExtension>,
    test: impl FnOnce(&mut RootActor<'_, TestExtension>),
) {
    host.role
        .executor
        .block_on(host.opened.detach())
        .unwrap()
        .unwrap();
    let root = host.role.config.product_home.parent().unwrap();
    let (mut config, _) = fresh_injected_attached_host(root);
    config.state_roots = host.role.config.state_roots.clone();
    config.store = host.role.config.store.clone();
    config.session = config.store.load(&host.role.config.session.id).unwrap();
    config.runtime_factory = host.role.config.runtime_factory.clone();
    let mut reopened =
        RootActor::open_blocking(config, host.role.actions, host.role.events.clone(), None)
            .unwrap();
    test(&mut reopened);
    // Keep the fixture's old host at the same released head and CAS revision.
    reopened
        .role
        .executor
        .block_on(reopened.opened.detach())
        .unwrap()
        .unwrap();
    host.opened = reopened.opened;
    host.role.config.session = reopened.role.config.session;
}

#[test]
fn accepted_wake_reopens_with_duplicate_instruction_and_acknowledges_once() {
    with_host(1, |host, runtime, _, _| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let _ = take_prompt(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
        );
        let intent = submissions(host)[0].clone();
        host.role
            .executor
            .block_on(async {
                let submission = host
                    .opened
                    .agent()
                    .unwrap()
                    .start_instruction(
                        plakous::agent::CommandId::new(&intent.command_id).unwrap(),
                        intent.canonical_command.clone(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    submission.acknowledgement().disposition(),
                    plakous::agent::CommandAckDisposition::Accepted
                );
                submission.into_turn().unwrap().result().await.unwrap();
            })
            .unwrap();

        host.role
            .config
            .store
            .save(&mut host.role.config.session)
            .unwrap();
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
        reopen_at_cut(host, |reopened| {
            assert_eq!(submissions(reopened).len(), 1);
            assert!(accepted(reopened, &submissions(reopened)[0]));
            assert_eq!(
                reopened.role.config.session.pending_queue,
                [] as [crate::hosted::sessions::queue::QueueItem; 0]
            );
            assert!(
                runtime
                    .read(|tree| tree.pending_mail("root").is_empty())
                    .unwrap()
            );
            let revision = runtime.read(|tree| tree.revision).unwrap();
            reopened.block(async |reopened| reopened.project_now().await);
            assert_eq!(runtime.read(|tree| tree.revision).unwrap(), revision);
        });
    });
}

#[test]
fn prepared_wake_reopen_discards_the_delivery_and_user_prompt_carries_unread_mail() {
    with_host(1, |host, runtime, actions, _| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let _ = take_prompt(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
        );
        let command_id = submissions(host)[0].command_id.clone();
        reopen_at_cut(host, |reopened| {
            assert!(
                runtime
                    .read(|tree| tree.command(&command_id).unwrap().withdrawn)
                    .unwrap()
            );
            assert!(
                reopened
                    .role
                    .config
                    .store
                    .load_intents(&reopened.role.config.session.id)
                    .unwrap()
                    .submission(&command_id)
                    .is_none()
            );
            assert_eq!(
                submissions(reopened),
                [] as [crate::hosted::sessions::projector::Submission; 0]
            );
            assert_eq!(
                reopened.role.config.session.pending_queue,
                [] as [crate::hosted::sessions::queue::QueueItem; 0]
            );
            assert_eq!(
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap(),
                1
            );
            actions
                .send(UserAction::Prompt("human next".into()))
                .unwrap();
            let (text, item, echoed) = take_prompt(
                reopened
                    .block(async |reopened| reopened.next_prompt(None).await)
                    .unwrap(),
            );
            assert_eq!(text, "human next");
            reopened
                .block(async |reopened| reopened.run_prompt(text, item, echoed, None).await)
                .unwrap();
            assert_eq!(reopened.role.config.session.root_turn_count, 1);
            assert_eq!(submissions(reopened).len(), 1);
            assert_eq!(
                root_batch(reopened, &submissions(reopened)[0])
                    .unwrap()
                    .message_ids
                    .len(),
                1
            );
            assert!(
                runtime
                    .read(|tree| tree.pending_mail("root").is_empty())
                    .unwrap()
            );
        });
    });
}

#[test]
fn pre_admission_wake_failure_is_disposable_without_pausing_user_work() {
    with_host(1, |host, runtime, actions, observed| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
        );
        host.role.child_wake.prepared_context = None;
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        assert_eq!(
            host.role.config.session.pending_queue,
            [] as [crate::hosted::sessions::queue::QueueItem; 0]
        );
        assert!(!host.role.recovery.blocked());
        assert_eq!(
            host.role.config.session.queue_drain_state,
            QueueDrainState::LiveAutoDrain
        );
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
        assert!(observed.try_iter().any(|event| matches!(
            event,
            HostEvent::Row(TranscriptRow::Notice(
                plakous_host_protocol::views::transcript::NoticeRow {
                    tone: plakous_host_protocol::views::transcript::NoticeTone::Error,
                    ..
                }
            ))
        )));
        actions
            .send(UserAction::Prompt("human after failure".into()))
            .unwrap();
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
        );
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(host.role.config.session.root_turn_count, 1);
        assert!(
            runtime
                .read(|tree| tree.pending_mail("root").is_empty())
                .unwrap()
        );
    });
}

#[test]
fn wake_store_failure_emits_error_and_stays_attached_even_when_suppression_save_fails() {
    with_host(1, |host, runtime, actions, observed| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let store = host.role.config.store.clone();
        host.role.config.store = Arc::new(
            crate::hosted::runtime::fault_store::FaultStore::refusing("injected store busy"),
        );
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(host.role.config.session.child_wake_suppressed);
        assert_eq!(
            host.role.config.session.pending_queue,
            [] as [crate::hosted::sessions::queue::QueueItem; 0]
        );
        assert_eq!(
            store
                .load_intents(&host.role.config.session.id)
                .unwrap()
                .submissions,
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
        assert_eq!(observed.try_iter().filter(|event| matches!(event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. })) if note.contains("injected store busy"))).count(), 1);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 2).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(observed.try_iter().next().is_none());
        host.role.config.store = store;
        host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 3).await)
            .unwrap();
        assert!(
            host.role
                .config
                .store
                .load(&host.role.config.session.id)
                .unwrap()
                .child_wake_suppressed
        );
        actions.send(UserAction::Quit).unwrap();
        assert!(matches!(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
            HostStep::Quit
        ));
    });
}

#[test]
fn transient_wake_refusal_discards_queue_and_intent_without_consuming_mail() {
    use plakous::agent::{CommandAckDisposition, ControlErrorKind};

    for kind in [ControlErrorKind::Backpressure, ControlErrorKind::QueueFull] {
        with_host(1, |host, runtime, actions, _| {
            let now = Instant::now();
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                    .unwrap(),
            );
            crate::hosted::runtime::turn_drive::stub_start_refusal(
                format!(
                    "plak:deliver:{}:{}",
                    submissions(host)[0].queue_item_id,
                    submissions(host)[0].queue_item_revision
                ),
                CommandAckDisposition::Rejected,
                kind,
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();

            assert!(
                host.role.config.session.pending_queue.is_empty(),
                "{kind:?}"
            );
            assert_eq!(
                submissions(host),
                [] as [crate::hosted::sessions::projector::Submission; 0]
            );
            assert!(host.role.config.session.child_wake_suppressed);
            assert!(!host.role.recovery.blocked());
            assert_eq!(
                host.role.config.session.queue_drain_state,
                QueueDrainState::LiveAutoDrain
            );
            let saved = host
                .role
                .config
                .store
                .load(&host.role.config.session.id)
                .unwrap();
            assert_eq!(
                saved.pending_queue,
                [] as [crate::hosted::sessions::queue::QueueItem; 0]
            );
            assert_eq!(
                host.role
                    .config
                    .store
                    .load_intents(&saved.id)
                    .unwrap()
                    .submissions,
                [] as [crate::hosted::sessions::projector::Submission; 0]
            );
            assert_eq!(
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap(),
                1
            );

            actions
                .send(UserAction::Prompt("human after refusal".into()))
                .unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            assert_eq!(host.role.config.session.root_turn_count, 1);
            assert!(
                runtime
                    .read(|tree| tree.pending_mail("root").is_empty())
                    .unwrap()
            );
        });
    }
}

/// Captures `plak.wake` WARN events, the lines `plak.log` would carry.
#[derive(Clone, Default)]
struct WakeWarnings(Arc<std::sync::Mutex<Vec<String>>>);

impl WakeWarnings {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for WakeWarnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        let metadata = event.metadata();
        if *metadata.level() == tracing::Level::WARN
            && matches!(metadata.target(), "plak.wake" | "plak.context")
        {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn with_wake_warnings(
    results: usize,
    test: impl FnOnce(
        &mut RootActor<'_, TestExtension>,
        &Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
        &HostEventReceiver<TestExtension>,
        &WakeWarnings,
    ),
) {
    let warnings = WakeWarnings::default();
    let captured = warnings.clone();
    tracing::subscriber::with_default(warnings.clone(), || {
        with_host(results, |host, runtime, _, observed| {
            test(host, runtime, observed, &captured);
        });
    });
}

#[test]
fn busy_context_meter_refresh_is_quiet_and_unavailable() {
    use crate::hosted::error::{StoreRefusal, read_faults};
    with_wake_warnings(1, |host, _, observed, warnings| {
        let _ = observed.try_iter().count();
        let _ = warnings.take();
        read_faults::inject(
            super::super::super::usage::CONTEXT_QUERY_FAILED,
            Some(StoreRefusal::Busy),
            1,
        );
        let result = host
            .role
            .executor
            .block_on(super::super::report_context(
                &host.opened,
                &host.role.events,
                "after turn publication",
                false,
                host.role.config.session.context_counters(),
            ))
            .expect("the executor drives the call")
            .unwrap();
        assert_eq!(
            result.disposition(),
            crate::hosted::context::ContextDisposition::Unavailable
        );
        let events: Vec<_> = observed.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, HostEvent::Usage(_)))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, HostEvent::Row(_))),
            "{events:?}"
        );
        let logged = warnings.take();
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains("refusal=\"busy\"")
                && logged[0].contains("stage=\"after turn publication\""),
            "{logged:?}"
        );
    });
}

#[test]
fn nontransient_context_meter_failure_keeps_a_stage_specific_error() {
    use crate::hosted::error::read_faults;
    with_host(1, |host, _, _, _| {
        read_faults::inject(super::super::super::usage::CONTEXT_QUERY_FAILED, None, 1);
        let error = host
            .role
            .executor
            .block_on(super::super::report_context(
                &host.opened,
                &host.role.events,
                "after recovery",
                false,
                host.role.config.session.context_counters(),
            ))
            .expect("the executor drives the call")
            .unwrap_err();
        assert!(error.message().contains("context meter after recovery:"));
    });
}

#[test]
fn a_transient_tree_feed_refusal_retries_and_wakes_exactly_once() {
    use crate::hosted::error::{StoreRefusal, read_faults};

    for refusal in [StoreRefusal::Busy, StoreRefusal::Unavailable] {
        with_wake_warnings(1, |host, runtime, observed, warnings| {
            let now = Instant::now();
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap();
            read_faults::inject(
                crate::hosted::agent::TREE_FEED_READ_FAILED,
                Some(refusal),
                1,
            );
            let ready = now + QUIET_WINDOW;
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(ready).await)
                    .unwrap(),
                HostStep::Continue
            ));
            assert!(!host.role.config.session.child_wake_suppressed);
            assert_eq!(notice_texts(observed), [] as [String; 0], "{refusal:?}");
            let logged = warnings.take();
            assert_eq!(logged.len(), 1, "{logged:?}");
            assert!(
                logged[0].contains(&format!("cause=\"{}\"", refusal.as_str())),
                "{logged:?}"
            );
            assert_eq!(
                runtime
                    .read(|tree| tree.pending_mail("root").len())
                    .unwrap(),
                1
            );

            // The backoff holds the next attempt; a retry then wakes once.
            assert!(matches!(
                host.block(async |host| host
                    .child_wake_prompt(ready + TRANSIENT_FIRST_DELAY / 2)
                    .await)
                    .unwrap(),
                HostStep::Continue
            ));
            let (text, item, echoed) = take_prompt(
                host.block(async |host| {
                    host.child_wake_prompt(ready + TRANSIENT_FIRST_DELAY).await
                })
                .unwrap(),
            );
            assert_eq!(submissions(host).len(), 1);
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            assert!(accepted(host, &submissions(host)[0]));
            assert!(
                runtime
                    .read(|tree| tree.pending_mail("root").is_empty())
                    .unwrap()
            );
            let later = ready + TRANSIENT_REARM;
            for at in [later, later + QUIET_WINDOW] {
                assert!(matches!(
                    host.block(async |host| host.child_wake_prompt(at).await)
                        .unwrap(),
                    HostStep::Continue
                ));
            }
            assert_eq!(submissions(host).len(), 1);
            assert_eq!(warnings.take(), [] as [String; 0]);
        });
    }
}

#[test]
fn low_storage_defers_child_wake_without_suppression_or_a_submission() {
    struct LowStorage;
    impl crate::hosted::runtime::fault_store::StoreFaults for LowStorage {
        fn storage_admission(&self) -> Option<crate::hosted::session_store::StorageAdmission> {
            Some(crate::hosted::session_store::StorageAdmission::Refused(
                "private volume".into(),
            ))
        }
        fn before(
            &self,
            _: crate::hosted::runtime::fault_store::StoreCall,
            _: Option<&crate::hosted::sessions::SessionRecord>,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    with_host(1, |host, runtime, _, observed| {
        let durable = host.role.config.store.clone();
        host.role.config.store = Arc::new(crate::hosted::runtime::fault_store::FaultStore::new(
            durable.clone(),
            LowStorage,
        ));
        let now = Instant::now();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(!host.role.config.session.child_wake_suppressed);
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
        assert_eq!(notice_texts(observed), [] as [String; 0]);
        host.role.config.store = durable;
        let retry = now + QUIET_WINDOW + TRANSIENT_FIRST_DELAY;
        assert!(matches!(
            host.block(async |host| host
                .child_wake_prompt(now + QUIET_WINDOW + TRANSIENT_FIRST_DELAY / 2)
                .await)
                .unwrap(),
            HostStep::Continue
        ));
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(retry).await)
                .unwrap(),
        );
        assert!(!host.role.config.session.child_wake_suppressed);
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(submissions(host).len(), 1);
        assert!(accepted(host, &submissions(host)[0]));
    });
}

/// Refuses as many submissions as it counts, as a product store another
/// writer holds would.
struct BusySubmissions(std::sync::atomic::AtomicUsize);

impl crate::hosted::runtime::fault_store::StoreFaults for BusySubmissions {
    fn before(
        &self,
        _: crate::hosted::runtime::fault_store::StoreCall,
        _: Option<&crate::hosted::sessions::SessionRecord>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn refusal(
        &self,
        call: crate::hosted::runtime::fault_store::StoreCall,
    ) -> Option<crate::hosted::error::StoreRefusal> {
        use std::sync::atomic::Ordering;
        let refused = call == crate::hosted::runtime::fault_store::StoreCall::SaveSubmission
            && self
                .0
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
        refused.then_some(crate::hosted::error::StoreRefusal::Busy)
    }
}

#[test]
fn a_busy_product_store_submission_retries_and_wakes_exactly_once() {
    with_wake_warnings(1, |host, runtime, observed, warnings| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        host.role.config.store = Arc::new(crate::hosted::runtime::fault_store::FaultStore::new(
            host.role.config.store.clone(),
            BusySubmissions(std::sync::atomic::AtomicUsize::new(1)),
        ));
        let ready = now + QUIET_WINDOW;
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(ready).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(!host.role.config.session.child_wake_suppressed);
        assert_eq!(notice_texts(observed), [] as [String; 0]);
        let logged = warnings.take();
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("cause=\"busy\""), "{logged:?}");
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        // The refused submission's batch is withdrawn with its mail unread.
        let (unresolved, unread) = runtime
            .read(|tree| {
                (
                    tree.commands()
                        .values()
                        .filter(|command| command.unresolved())
                        .count(),
                    tree.pending_mail("root").len(),
                )
            })
            .unwrap();
        assert_eq!((unresolved, unread), (0, 1));

        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(ready + TRANSIENT_FIRST_DELAY).await)
                .unwrap(),
        );
        assert_eq!(submissions(host).len(), 1);
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert!(accepted(host, &submissions(host)[0]));
        assert!(
            runtime
                .read(|tree| tree.pending_mail("root").is_empty())
                .unwrap()
        );
        let later = ready + TRANSIENT_REARM;
        for at in [later, later + QUIET_WINDOW] {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
        }
        assert_eq!(submissions(host).len(), 1);
        assert_eq!(warnings.take(), [] as [String; 0]);
    });
}

#[test]
fn spent_transient_retries_pause_with_a_rearm_that_later_wakes() {
    use crate::hosted::error::{StoreRefusal, read_faults};

    with_wake_warnings(1, |host, runtime, observed, warnings| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let site = super::super::super::usage::CONTEXT_QUERY_FAILED;
        let attempts = TRANSIENT_RETRIES + 2;
        read_faults::inject(
            site,
            Some(StoreRefusal::Unavailable),
            usize::try_from(attempts).unwrap(),
        );
        let mut at = now + QUIET_WINDOW;
        for attempt in 1..=attempts {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
            let notices = notice_texts(observed);
            if attempt == TRANSIENT_RETRIES + 1 {
                assert_eq!(notices.len(), 1, "{notices:?}");
                assert!(
                    notices[0].contains("paused")
                        && notices[0].contains("unavailable")
                        && !notices[0].contains("until the next prompt"),
                    "{notices:?}"
                );
            } else {
                assert_eq!(notices, [] as [String; 0], "attempt {attempt}");
            }
            assert_eq!(warnings.take().len(), 1, "attempt {attempt}");
            let delay = if attempt <= TRANSIENT_RETRIES {
                TRANSIENT_FIRST_DELAY * 2u32.pow(attempt - 1)
            } else {
                TRANSIENT_REARM
            };
            // Nothing retries before the delay is over.
            assert!(matches!(
                host.block(async |host| host
                    .child_wake_prompt(at + delay.saturating_sub(Duration::from_millis(1)))
                    .await)
                    .unwrap(),
                HostStep::Continue
            ));
            at += delay;
        }
        assert!(!host.role.config.session.child_wake_suppressed);
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );

        // The re-arm finds the store answering again and wakes once.
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(at).await)
                .unwrap(),
        );
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(submissions(host).len(), 1);
        assert!(
            runtime
                .read(|tree| tree.pending_mail("root").is_empty())
                .unwrap()
        );
    });
}

#[test]
fn a_permanent_read_refusal_still_pauses_until_the_next_prompt() {
    use crate::hosted::error::read_faults;

    with_wake_warnings(1, |host, runtime, observed, warnings| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        read_faults::inject(crate::hosted::agent::TREE_FEED_READ_FAILED, None, 1);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(host.role.config.session.child_wake_suppressed);
        let notices = notice_texts(observed);
        assert!(
            notices
                .iter()
                .any(|note| note.contains("paused until the next prompt")
                    && note.contains("integrity")),
            "{notices:?}"
        );
        let logged = warnings.take();
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("cause=\"refused\""), "{logged:?}");
        for at in [now + TRANSIENT_REARM, now + TRANSIENT_REARM * 2] {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
        }
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
    });
}

#[test]
fn staggered_results_reset_the_quiet_window_and_coalesce() {
    let now = Instant::now();
    let mut wake = RootWake::default();
    assert!(!wake.observe("session", vec!["m1".into()], now));
    let later = now + Duration::from_secs(1);
    let batch = vec!["m1".into(), "m2".into()];
    assert!(!wake.observe("session", batch.clone(), later));
    assert!(!wake.observe("session", batch.clone(), now + QUIET_WINDOW));
    assert!(wake.observe("session", batch, later + QUIET_WINDOW));
}

#[test]
fn runtime_shutdown_during_wake_compaction_parks_instead_of_deferring() {
    with_fixture(1, true, |host, _, _, observed| {
        let agent = host.opened.agent().unwrap().clone();
        let injection = crate::hosted::runtime::test_kit::scripted_mut(&mut host.role.config);
        let runtime = Arc::clone(&injection.runtime);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_stop = Arc::clone(&stopped);
        injection.runtime = Arc::new(move |role| {
            if role == crate::hosted::runtime::RuntimeRole::Compact {
                // Stop after the pending-context read, before the compact
                // endpoint is called: this is not a failed read.
                // The factory runs on the host's executor: stop on another.
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            plakous::application::ApplicationExecutor::new()
                                .unwrap()
                                .block_on(agent.shutdown())
                                .unwrap()
                                .unwrap();
                        })
                        .join()
                        .unwrap();
                });
                stopped.store(true, std::sync::atomic::Ordering::Release);
            }
            runtime(role)
        });
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(observed_stop.load(std::sync::atomic::Ordering::Acquire));
        assert!(host.role.config.session.child_wake_suppressed);
        assert!(host.role.child_wake.retry.is_none());
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        let events: Vec<_> = observed.try_iter().collect();
        assert!(events.iter().any(|event| matches!(event,
            HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text, .. }))
            if text.starts_with("Sub-agent auto-continue") && text.contains("paused until the next prompt")
        )), "{events:?}");
    });
}

#[test]
fn wake_preflight_attempts_compaction_before_preparing_delivery() {
    with_fixture(1, true, |host, runtime, _, observed| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        assert_eq!(
            host.role.config.session.pending_queue,
            [] as [crate::hosted::sessions::queue::QueueItem; 0]
        );
        assert!(host.role.config.session.child_wake_suppressed);
        assert!(
            host.role.child_wake.retry.is_none(),
            "compaction errors must park, not defer"
        );
        let events: Vec<_> = observed.try_iter().collect();
        assert!(
            events.iter().any(|event| matches!(
                event, HostEvent::ToolLine { name, state, .. } if name == "compact" && state == "running"
            )),
            "events: {events:?}"
        );
        assert!(!events.iter().any(|event| matches!(
            event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. }))
                if note.contains("no unresolved product work")
        )));
        assert!(events.iter().any(|event| matches!(
            event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. }))
                if note.starts_with("Sub-agent auto-continue")
        )));
        assert!(!events.iter().any(|event| matches!(
            event, HostEvent::Row(TranscriptRow::Notice(plakous_host_protocol::views::transcript::NoticeRow { text: note, .. }))
                if note == super::super::pending::AUTO_CONTINUE_PAUSE_TEXT
        )), "a reported wake pause wrote a second line: {events:?}");
        assert_eq!(
            runtime
                .read(|tree| tree.pending_mail("root").len())
                .unwrap(),
            1
        );
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 4).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(!observed.try_iter().any(|event| matches!(
            event, HostEvent::ToolLine { name, state, .. } if name == "compact" && state == "running"
        )));
        let persisted = host
            .role
            .config
            .store
            .load(&host.role.config.session.id)
            .unwrap();
        assert!(persisted.child_wake_suppressed);
    });
}

#[test]
fn reopen_with_unread_result_admits_once_and_keeps_the_delivery_journal() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = fresh_injected_attached_host(dir.path());
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        &config.session.id,
        "root",
        "owner",
        config.session.workspace_root.clone(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap();
    tree.submit_result(
        &child.agent_id,
        &SubmitResultRequest {
            turn_token: 1,
            output_json: r#"{"ok":true}"#.into(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&child.agent_id).unwrap();
    tree.settle_for_test();
    let runtime =
        crate::hosted::topology_runtime::insert_root(config.session.id.clone(), tree, None)
            .block()
            .unwrap();
    let (actions, receiver) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (events, observed) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(events.clone()),
        None,
    )
    .unwrap();
    let store = host.role.config.store.clone();
    let roots = host.role.config.state_roots.clone();
    let id = host.role.config.session.id.clone();
    host.role.config.session.touch();
    store.save(&mut host.role.config.session).unwrap();
    actions.send(UserAction::Quit).unwrap();
    assert!(matches!(
        host.block(async |host| host.next_prompt(None).await)
            .unwrap(),
        HostStep::Quit
    ));
    assert_eq!(
        host.role.config.session.pending_queue,
        [] as [crate::hosted::sessions::queue::QueueItem; 0]
    );
    assert_eq!(
        host.role.config.session.queue_drain_state,
        QueueDrainState::RestoredPaused
    );
    host.block(async |host| host.release().await).unwrap();
    observed.try_iter().for_each(drop);

    let (mut config, _) = fresh_injected_attached_host(dir.path());
    config.store = store.clone();
    config.state_roots = roots.clone();
    config.session = store.load(&id).unwrap();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(events.clone()),
        None,
    )
    .unwrap();
    let now = Instant::now();
    assert!(matches!(
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap(),
        HostStep::Continue
    ));
    let (text, item, echoed) = take_prompt(
        host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
            .unwrap(),
    );
    host.block(async |host| host.run_prompt(text, item, echoed, None).await)
        .unwrap();
    assert_eq!(host.role.config.session.root_turn_count, 1);
    let journal = submissions(&host)[0].clone();
    assert!(accepted(&host, &journal));
    host.block(async |host| host.release().await).unwrap();

    let (mut config, _) = fresh_injected_attached_host(dir.path());
    config.store = store.clone();
    config.state_roots = roots;
    config.session = store.load(&id).unwrap();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(events),
        None,
    )
    .unwrap();
    assert!(matches!(
        host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 2).await)
            .unwrap(),
        HostStep::Continue
    ));
    assert!(matches!(
        host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 3).await)
            .unwrap(),
        HostStep::Continue
    ));
    assert_eq!(host.role.config.session.root_turn_count, 1);
    // Reopen preserves the exact immutable submission, including its bytes.
    assert_eq!(submissions(&host)[0], journal);
    assert!(
        runtime
            .read(|tree| tree.pending_mail("root").is_empty())
            .unwrap()
    );
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn finding_does_not_wake_but_question_does_and_resets_quiet_window() {
    with_host(0, |host, runtime, _, _| {
        let child = runtime
            .mutate_then_emit(false, |tree| {
                tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                    .map_err(|error| error.message)
            })
            .block()
            .unwrap();
        let mail = |purpose, body: &str| SendAgentMessageRequest {
            acknowledge_recovery: None,
            refresh: None,
            agent_id: "root".into(),
            message: body.into(),
            purpose: Some(purpose),
            priority: None,
            in_reply_to: None,
            output_schema_json: None,
        };
        runtime
            .mutate_then_emit(false, {
                let (child, mail) = (child.clone(), mail);
                move |tree| {
                    tree.send_agent_message(
                        &child.agent_id,
                        &mail(MessagePurpose::Finding, "finding"),
                        None,
                    )
                    .map_err(|error| error.message)
                }
            })
            .block()
            .unwrap();
        let now = Instant::now();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        runtime
            .mutate_then_emit(false, {
                let (child, mail) = (child.clone(), mail);
                move |tree| {
                    tree.send_agent_message(
                        &child.agent_id,
                        &mail(MessagePurpose::Question, "question"),
                        None,
                    )
                    .map_err(|error| error.message)
                }
            })
            .block()
            .unwrap();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW * 2).await)
                .unwrap(),
        );
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(
            root_batch(host, &submissions(host)[0])
                .unwrap()
                .message_ids
                .len(),
            2
        );
    });
}

#[test]
fn a_noninteractive_face_never_reenables_wakes_from_home_configuration() {
    struct EnabledSurface;
    impl crate::hosted::runtime::SurfaceHandler<TestExtension> for EnabledSurface {
        fn child_wake_enabled(&self) -> Option<bool> {
            Some(true)
        }

        fn dispatch(
            &self,
            _: crate::hosted::runtime::test_kit::ProbeIntent,
            _: crate::hosted::runtime::SurfaceFacts<'_>,
            _: &crate::hosted::runtime::Sender<TestExtension>,
        ) -> crate::hosted::runtime::SurfaceEffect {
            crate::hosted::runtime::SurfaceEffect::default()
        }

        fn publish_template_readiness(
            &self,
            _: &[plakous_host_protocol::views::ProviderSection],
            _: &crate::hosted::runtime::Sender<TestExtension>,
        ) {
        }

        fn readiness_read(&self) -> crate::hosted::runtime::ReadinessRead {
            Box::new(|| Ok((Vec::new(), Vec::new())))
        }
    }
    with_host(1, |host, _, _, _| {
        host.role.config.interactive = false;
        host.role.config.auto_continue = false;
        host.role.config.surface = Some(Box::new(EnabledSurface));
        let now = Instant::now();
        assert!(!host.role.config.prompt_host_facts().host_wakes);
        for at in [now, now + QUIET_WINDOW] {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
        }
        assert!(!host.role.config.auto_continue);
        assert_eq!(
            submissions(host),
            [] as [crate::hosted::sessions::projector::Submission; 0]
        );
        host.role.config.interactive = true;
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        assert!(host.role.config.auto_continue);
        assert!(host.role.config.prompt_host_facts().host_wakes);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Prompt { .. }
        ));
    });
}

#[test]
fn disabled_interrupt_recovery_paused_queue_and_user_ingress_prevent_wake() {
    with_host(1, |host, _, actions, _| {
        let now = Instant::now();
        host.role.config.auto_continue = false;
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        host.role.config.auto_continue = true;
        let store = host.role.config.store.clone();
        host.suppress_child_wake(None).unwrap();
        host.role.config.session = store.load(&host.role.config.session.id).unwrap();
        assert!(host.role.config.session.child_wake_suppressed);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        actions
            .send(UserAction::Prompt("reset suppression".into()))
            .unwrap();
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
        );
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        host.role.recovery = crate::hosted::runtime::host_loop::RootRecovery::Due;
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        host.role.recovery = crate::hosted::runtime::host_loop::RootRecovery::Clear;
        host.role.config.session.queue_drain_state = QueueDrainState::RestoredPaused;
        host.role
            .config
            .session
            .pending_queue
            .push(SessionQueueItem::new("restored prompt"));
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        host.role.config.session.pending_queue.clear();
        host.role.config.session.queue_drain_state = QueueDrainState::LiveAutoDrain;
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        actions
            .send(UserAction::Prompt("human prompt".into()))
            .unwrap();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
        );
        assert_eq!(text, "human prompt");
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(host.role.config.session.root_turn_count, 2);
        assert!(
            !submissions(host)
                .last()
                .unwrap()
                .command_id
                .starts_with(crate::hosted::driver::wake::WakeIdentity::ROOT_PREFIX)
        );
        assert_eq!(
            root_batch(host, &submissions(host)[0])
                .unwrap()
                .message_ids
                .len(),
            1
        );
        assert!(root_batch(host, submissions(host).last().unwrap()).is_none());
    });
}

#[derive(Default)]
struct WakeJobFixture(std::sync::Mutex<Option<plakous::tools::JoinedProcessSessions>>);

impl plakous::tools::ToolExecutor for WakeJobFixture {
    fn execute(
        self: Arc<Self>,
        _: plakous::tools::ToolInvocation,
        context: plakous::tools::ToolContext,
    ) -> plakous::tools::ToolFuture {
        Box::pin(async move {
            use plakous::tools::*;
            let sessions = context.environment().joined_process_sessions().unwrap();
            let shell = JoinedProcessShellProfile::new("/bin/sh", [String::from("-c")]).unwrap();
            let request = JoinedProcessStartRequest::new(
                JoinedProcessCommand::shell(shell, "read line; exit 0").unwrap(),
                ".",
                Vec::new(),
                true,
                JoinedProcessTerminalMode::Pipes,
            )
            .unwrap();
            let id = sessions
                .start(
                    request,
                    OperationContext::new(context.cancellation().clone()),
                )
                .unwrap();
            plakous_tools::internal::promote(&sessions, id).unwrap();
            *self.0.lock().unwrap() = Some(sessions.clone());
            Ok(plakous_tools::internal::process_session_active(
                ToolOutcome::success_text("background job running").unwrap(),
                &sessions,
                id,
            ))
        })
    }
}

impl WakeJobFixture {
    fn complete(&self, host: &RootActor<'_, TestExtension>, number: u32) {
        let sessions = self.0.lock().unwrap().clone().unwrap();
        let id = sessions.session_for_number(number).unwrap();
        sessions
            .write_stdin(
                id,
                b"done\n",
                plakous::tools::JoinedProcessInputDisposition::KeepOpen,
            )
            .unwrap();
        host.role
            .executor
            .block_on(async {
                // A liveness bound only: generous, so load never trips it.
                tokio::time::timeout(Duration::from_secs(30), async {
                    while sessions.joined_terminal_status(id).is_none() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            })
            .unwrap();
        sessions.join(id).unwrap();
        assert_eq!(
            sessions
                .jobs()
                .iter()
                .find(|job| job.number == number)
                .unwrap()
                .status,
            plakous::tools::JobStatus::Exited(Some(0))
        );
    }

    fn configure(
        self: &Arc<Self>,
        config: &mut crate::hosted::runtime::HostConfig<TestExtension>,
        jobs_per_turn: &[usize],
    ) {
        use plakous::model::*;
        use plakous::tools::*;
        use plakous_offline_crash_harness::{
            BoundaryController, scripted_topology_runtime_binding,
        };
        let definition = ToolDefinition::new(
            ToolName::new("wake_job").unwrap(),
            "1.0.0",
            "Start a controlled offline process.",
            ToolInputContract::structured(serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object", "properties": {}, "required": [], "additionalProperties": false
            }))
            .unwrap(),
            ToolOutputContract::model_content(1, 1024).unwrap(),
            ToolConcurrency::Serial,
            ToolEffect::Mutating,
        )
        .unwrap();
        let tools = vec![ToolRegistration::new(
            RegisteredToolId::new("wake-job.registration").unwrap(),
            ToolExecutorId::new("wake-job.executor").unwrap(),
            ToolExecutorBindingIdentity::new(1, &[b"wake-job.executor"]).unwrap(),
            definition,
            self.clone(),
        )];
        let mut steps = Vec::new();
        for count in jobs_per_turn {
            for _ in 0..*count {
                steps.push(serde_json::json!({
                    "output": {"tool": {"name": "wake_job", "arguments": {}}},
                    "finish": "tool_calls"
                }));
            }
            steps.push(serde_json::json!({"output": {"text": "waiting for completion"}}));
        }
        let script = Arc::new(
            serde_json::from_value::<plakous_offline_crash_harness::script::ScriptPlan>(
                serde_json::json!({
                    "version": 1, "steps": steps
                }),
            )
            .unwrap(),
        );
        let workspace = config.cwd.clone();
        let controller = BoundaryController::quiet_from_evidence_path(
            plakous_offline_crash_harness::protocol::CrashBoundary::None,
            workspace.join("wake-evidence.jsonl"),
        )
        .unwrap();
        let cursor = Arc::new(std::sync::atomic::AtomicU64::new(1));
        crate::hosted::runtime::test_kit::scripted_mut(config).runtime = Arc::new(move |_| {
            scripted_topology_runtime_binding(
                &workspace,
                controller.clone(),
                script.clone(),
                cursor.clone(),
                tools.clone(),
            )
            .map_err(|error| error.to_string())
        });
    }
}

pub(super) fn post_child_result(runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime) {
    runtime
        .mutate_then_emit(false, |tree| {
            let child = tree
                .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map_err(|error| error.message)?;
            tree.submit_result(
                &child.agent_id,
                &SubmitResultRequest {
                    turn_token: 1,
                    output_json: r#"{"ok":true}"#.into(),
                },
                None,
            )
            .map_err(|error| error.message)?;
            tree.record_turn_completed(&child.agent_id)
                .map_err(|error| error.message)
        })
        .block()
        .unwrap();
}

#[test]
fn thirty_consecutive_wakes_admit_fresh_completions_without_a_user_prompt() {
    let jobs = Arc::new(WakeJobFixture::default());
    with_configured_fixture(
        1,
        false,
        |config, _| jobs.configure(config, &[1; 30]),
        |host, runtime, _, _| {
            for cycle in 1..=30 {
                let mail_ids = runtime
                    .read(|tree| {
                        tree.pending_mail("root")
                            .into_iter()
                            .map(|mail| mail.message_id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap();
                assert_eq!(mail_ids.len(), 1);
                let now = Instant::now();
                assert!(matches!(
                    host.block(async |host| host.child_wake_prompt(now).await)
                        .unwrap(),
                    HostStep::Continue
                ));
                let step = host
                    .block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                    .unwrap();
                assert!(
                    matches!(step, HostStep::Prompt { .. }),
                    "wake cycle {cycle} was refused"
                );
                let (text, item, echoed) = take_prompt(step);
                assert!(is_wake_delivery(
                    &host.role.config.session,
                    item.as_ref().unwrap()
                ));
                let intents = host
                    .role
                    .config
                    .store
                    .load_intents(&host.role.config.session.id)
                    .unwrap();
                let intent = intents.submissions.last().unwrap();
                assert_eq!(
                    runtime
                        .read(|tree| tree
                            .command(&intent.command_id)
                            .unwrap()
                            .message_ids
                            .clone())
                        .unwrap(),
                    mail_ids
                );
                let notice_ids = if cycle == 1 {
                    String::new()
                } else {
                    format!("p{}", cycle - 1)
                };
                assert_eq!(intent.command_id.rsplit(':').next().unwrap(), notice_ids);
                host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                    .unwrap();
                host.block(async |host| host.project_now().await);
                assert!(
                    runtime
                        .read(|tree| tree.pending_mail("root").is_empty())
                        .unwrap()
                );
                let running = host.opened.agent().unwrap().jobs();
                assert_eq!(running.len(), 1);
                assert_eq!(running[0].number, cycle);
                assert_eq!(running[0].status, plakous::tools::JobStatus::Running);
                if cycle < 30 {
                    jobs.complete(host, cycle);
                    post_child_result(runtime);
                }
            }
        },
    );
}

#[test]
fn post_terminal_jobs_and_child_result_wake_beyond_twenty_four_turns() {
    assert_eq!(QUIET_WINDOW, Duration::from_secs(2));
    for coalesce in [false, true] {
        let jobs = Arc::new(WakeJobFixture::default());
        with_configured_fixture(
            1,
            false,
            |config, _| jobs.configure(config, &[2, 0, 0, 0, 0]),
            |host, runtime, _, _| {
                let child = runtime
                    .mutate_then_emit(false, |tree| {
                        let child = tree
                            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                            .map_err(|error| error.message)?;
                        tree.set_active_turn(&child.agent_id, true)
                            .map_err(|error| error.message)?;
                        Ok(child)
                    })
                    .block()
                    .unwrap();
                let now = Instant::now();
                host.block(async |host| host.child_wake_prompt(now).await)
                    .unwrap();
                let (text, item, echoed) = take_prompt(
                    host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                        .unwrap(),
                );
                host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                    .unwrap();
                assert!(accepted(host, submissions(host).last().unwrap()));
                assert_eq!(host.opened.agent().unwrap().jobs().len(), 2);
                assert!(
                    runtime
                        .read(|tree| tree.nodes()[&child.agent_id].active_turn)
                        .unwrap()
                );
                let first = now + Duration::from_secs(10);
                let second = first + Duration::from_secs(10);
                for (number, at) in [(1, first), (2, second)] {
                    jobs.complete(host, number);
                    assert!(matches!(
                        host.block(async |host| host.child_wake_prompt(at).await)
                            .unwrap(),
                        HostStep::Continue
                    ));
                    if !coalesce || number == 1 {
                        let (text, item, echoed) = take_prompt(
                            host.block(async |host| {
                                host.child_wake_prompt(at + QUIET_WINDOW).await
                            })
                            .unwrap(),
                        );
                        assert_eq!(
                            submissions(host)
                                .last()
                                .unwrap()
                                .command_id
                                .rsplit(':')
                                .next()
                                .unwrap(),
                            format!("p{number}")
                        );
                        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                            .unwrap();
                    }
                }
                let arrived = second + Duration::from_secs(1);
                runtime
                    .mutate_then_emit(false, {
                        let child = child.clone();
                        move |tree| {
                            tree.submit_result(
                                &child.agent_id,
                                &SubmitResultRequest {
                                    turn_token: 1,
                                    output_json: r#"{"ok":true}"#.into(),
                                },
                                None,
                            )
                            .map_err(|error| error.message)?;
                            tree.record_turn_completed(&child.agent_id)
                                .map_err(|error| error.message)
                        }
                    })
                    .block()
                    .unwrap();
                let mail_ids = runtime
                    .read(|tree| {
                        tree.pending_mail("root")
                            .into_iter()
                            .map(|mail| mail.message_id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap();
                assert!(matches!(
                    host.block(async |host| host.child_wake_prompt(arrived).await)
                        .unwrap(),
                    HostStep::Continue
                ));
                assert!(matches!(
                    host.block(async |host| host
                        .child_wake_prompt(
                            arrived + QUIET_WINDOW.checked_sub(Duration::from_millis(1)).unwrap()
                        )
                        .await)
                        .unwrap(),
                    HostStep::Continue
                ));
                let (text, item, echoed) = take_prompt(
                    host.block(async |host| host.child_wake_prompt(arrived + QUIET_WINDOW).await)
                        .unwrap(),
                );
                let intents = host
                    .role
                    .config
                    .store
                    .load_intents(&host.role.config.session.id)
                    .unwrap();
                let intent = intents.submissions.last().unwrap();
                assert_eq!(
                    runtime
                        .read(|tree| tree
                            .command(&intent.command_id)
                            .unwrap()
                            .message_ids
                            .clone())
                        .unwrap(),
                    mail_ids
                );
                assert_eq!(
                    intent.command_id.rsplit(':').next().unwrap(),
                    if coalesce { "p2" } else { "" }
                );
                host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                    .unwrap();
                assert_eq!(
                    host.opened.agent().unwrap().jobs(),
                    [] as [plakous_tools::JobView; 0]
                );
                assert!(
                    runtime
                        .read(|tree| tree.pending_mail("root").is_empty())
                        .unwrap()
                );
                assert!(matches!(
                    host.block(async |host| host
                        .child_wake_prompt(arrived + QUIET_WINDOW * 2)
                        .await)
                        .unwrap(),
                    HostStep::Continue
                ));
                let item = host
                    .role
                    .config
                    .session
                    .enqueue_live("next user prompt")
                    .unwrap();
                host.role
                    .config
                    .store
                    .save(&mut host.role.config.session)
                    .unwrap();
                host.block(async |host| {
                    host.run_prompt(item.text.clone(), Some(item), false, None)
                        .await
                })
                .unwrap();
                assert!(root_batch(host, submissions(host).last().unwrap()).is_none());
                assert_eq!(
                    host.opened.agent().unwrap().jobs(),
                    [] as [plakous_tools::JobView; 0]
                );
            },
        );
    }
}

#[test]
fn process_exit_raises_the_pending_indicator_and_a_wake_clears_it() {
    let jobs = Arc::new(WakeJobFixture::default());
    with_configured_fixture(
        0,
        false,
        |config, _| jobs.configure(config, &[1, 0]),
        |host, _, actions, observed| {
            actions.send(UserAction::Prompt("start".into())).unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            let _ = observed.try_iter().count();
            jobs.complete(host, 1);
            host.publish_pending_continuation();
            assert!(observed.try_iter().any(|event| matches!(
                event,
                HostEvent::PendingContinuation {
                    process_exits: 1,
                    results: 0,
                    questions: 0,
                    ..
                }
            )));
            let now = Instant::now();
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            assert!(observed.try_iter().any(|event| matches!(
                event,
                HostEvent::PendingContinuation {
                    process_exits: 0,
                    ..
                }
            )));
        },
    );
}

#[test]
fn a_terminal_unseen_process_exit_survives_reopen_in_the_indicator() {
    let jobs = Arc::new(WakeJobFixture::default());
    with_configured_fixture(
        0,
        false,
        |config, _| jobs.configure(config, &[1, 0]),
        |host, _, actions, observed| {
            actions.send(UserAction::Prompt("start".into())).unwrap();
            let (text, item, echoed) = take_prompt(
                host.block(async |host| host.next_prompt(None).await)
                    .unwrap(),
            );
            host.block(async |host| host.run_prompt(text, item, echoed, None).await)
                .unwrap();
            jobs.complete(host, 1);
            let _ = observed.try_iter().count();
            reopen_at_cut(host, |_| {
                assert!(observed.try_iter().any(|event| matches!(
                    event,
                    HostEvent::PendingContinuation {
                        process_exits: 1,
                        ..
                    }
                )));
            });
        },
    );
}

#[test]
fn queued_user_prompt_and_shutdown_outrank_a_ready_wake() {
    with_host(1, |host, _, _, _| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        let item = host
            .role
            .config
            .session
            .enqueue_live("queued user prompt")
            .unwrap();
        host.role
            .config
            .store
            .save(&mut host.role.config.session)
            .unwrap();
        host.role.pending_start = Some(item);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        let (text, item, echoed) = take_prompt(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
        );
        assert_eq!(text, "queued user prompt");
        host.block(async |host| host.run_prompt(text, item, echoed, None).await)
            .unwrap();
        assert_eq!(
            root_batch(host, &submissions(host)[0])
                .unwrap()
                .message_ids
                .len(),
            1
        );
    });
    with_host(1, |host, _, actions, _| {
        let now = Instant::now();
        host.block(async |host| host.child_wake_prompt(now).await)
            .unwrap();
        actions.send(UserAction::Quit).unwrap();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(matches!(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
            HostStep::Quit
        ));
        assert_eq!(host.role.config.session.root_turn_count, 0);
    });
}

fn run_user_prompt(
    host: &mut RootActor<'_, TestExtension>,
    actions: &UserActionSender<TestExtension>,
    text: &str,
) {
    actions.send(UserAction::Prompt(text.into())).unwrap();
    let (text, item, echoed) = take_prompt(
        host.block(async |host| host.next_prompt(None).await)
            .unwrap(),
    );
    host.block(async |host| host.run_prompt(text, item, echoed, None).await)
        .unwrap();
}

#[test]
fn a_held_root_parks_automatic_wake_until_a_new_prompt() {
    use crate::hosted::sessions::projector::{
        RootInterrupt, RootInterruptCause, RootLossIntent, RootStopAnchor,
    };

    with_host(0, |host, runtime, actions, _| {
        let config = &mut host.role.config;
        config.resume_after_loss = crate::hosted::runtime::ResumeAfterLoss::Hold;
        config.store.save(&mut config.session).unwrap();
        config
            .store
            .write_root_loss(
                &config.session.id,
                RootLossIntent::Interrupt(RootInterrupt {
                    anchor: RootStopAnchor::Turn {
                        turn_id: "lost-before-automatic-wake".into(),
                    },
                    cause: RootInterruptCause::OwnerLost,
                }),
            )
            .unwrap();
        post_child_result(runtime);
        let now = Instant::now();
        for at in [now, now + QUIET_WINDOW] {
            assert!(matches!(
                host.block(async |host| host.child_wake_prompt(at).await)
                    .unwrap(),
                HostStep::Continue
            ));
        }
        assert_eq!(
            host.role.child_wake.diagnostics.last_decision(),
            Some(("parked", "root_loss_continuation"))
        );

        run_user_prompt(host, actions, "continue with new instructions");
        post_child_result(runtime);
        let now = Instant::now();
        let _ = host.block(async |host| host.child_wake_prompt(now).await);
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                .unwrap(),
            HostStep::Prompt { .. }
        ));
    });
}

/// A stop, then a prompt: the prompt's admission clears wake suppression, so
/// a child result wakes the root. The recorded stop does not keep refusing.
#[test]
fn a_prompt_after_a_stop_lets_a_child_result_wake_the_root() {
    with_host(0, |host, runtime, actions, _| {
        run_user_prompt(host, actions, "store it");
        let ticket = actions.request_stop().unwrap();
        // The idle owner takes the stop. Calling it beside the mailbox would
        // leave the action for the next prompt to consume.
        assert!(matches!(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert_eq!(actions.stop_settled(ticket), Some(Ok(())));
        run_user_prompt(host, actions, "again");
        assert!(!host.role.config.session.child_wake_suppressed);
        post_child_result(runtime);
        let now = Instant::now();
        assert!(matches!(
            host.block(async |host| host.child_wake_prompt(now).await)
                .unwrap(),
            HostStep::Continue
        ));
        assert!(
            matches!(
                host.block(async |host| host.child_wake_prompt(now + QUIET_WINDOW).await)
                    .unwrap(),
                HostStep::Prompt { .. }
            ),
            "a child result after the prompt did not wake the root"
        );
    });
}

/// After the stop is recorded, and with no later prompt, a child result
/// does not wake the root. Suppression is the refusal.
#[test]
fn a_child_result_does_not_wake_a_stopped_root() {
    with_host(0, |host, runtime, actions, _| {
        run_user_prompt(host, actions, "store it");
        let ticket = actions.request_stop().unwrap();
        host.block(async |host| host.stop_session(ticket, None).await);
        assert_eq!(actions.stop_settled(ticket), Some(Ok(())));
        assert!(host.role.config.session.child_wake_suppressed);
        post_child_result(runtime);
        let now = Instant::now();
        for at in [now, now + QUIET_WINDOW, now + QUIET_WINDOW * 2] {
            assert!(
                matches!(
                    host.block(async |host| host.child_wake_prompt(at).await)
                        .unwrap(),
                    HostStep::Continue
                ),
                "a child result woke a stopped root"
            );
        }
    });
}
