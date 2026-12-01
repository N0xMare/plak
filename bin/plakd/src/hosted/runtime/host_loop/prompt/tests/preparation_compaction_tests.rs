use super::*;
use crate::hosted::surface_protocol::UserAction;
use plakous_host_protocol::status::HostPhase;
use plakous_offline_crash_harness::evidence::{EvidenceKind, read_evidence};
use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
use std::time::Duration;

fn compacting_config(
    root: &std::path::Path,
) -> (
    crate::hosted::runtime::HostConfig<TestExtension>,
    std::path::PathBuf,
) {
    let script: Arc<ScriptPlan> = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version":SCRIPT_VERSION, "maximum_projected_input":100_000,
            "content_sensitive_projection":true, "fold":{"stall":1000},
            "steps":[{"output":{"text":"x".repeat(70_000)}},
                {"output":{"text":"latest protected answer"}},
                {"output":{"text":"must not dispatch"}}]
        }))
        .unwrap(),
    );
    let (mut config, evidence) =
        crate::hosted::runtime::recover_tests::scripted_host_with(root, script.clone());
    let controller = plakous_offline_crash_harness::BoundaryController::quiet_from_evidence_path(
        plakous_offline_crash_harness::protocol::CrashBoundary::None,
        evidence.clone(),
    )
    .unwrap();
    let workspace = config.cwd.clone();
    let cursor = Arc::new(std::sync::atomic::AtomicU64::new(1));
    config.runtime_factory = Arc::new(crate::hosted::runtime::ScriptedRuntimeFactory {
        rebind_target: crate::hosted::runtime::test_kit::scripted(&config)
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
                    script.clone(),
                    cursor.clone(),
                )
            }
            .map_err(|error| error.to_string())
        }),
        observe: Arc::new(|_, _| {}),
        child_runtime: None,
        profile_route: None,
        rebind_builds: Mutex::new(Vec::new()),
    });
    config.compaction_enabled = true;
    (config, evidence)
}

#[test]
fn stop_during_paid_scheduled_compaction_finishes_its_receipt_without_a_root_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let (config, evidence) = compacting_config(root.path());
    let (actions, receiver) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (wire, events) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(wire),
        None,
    )
    .unwrap();
    seed_compactable_history(&host);
    let source = host.opened.locator();
    let item = host
        .role
        .config
        .session
        .enqueue_live("p".repeat(50_000))
        .unwrap();
    host.role
        .config
        .store
        .save(&mut host.role.config.session)
        .unwrap();
    events.try_iter().for_each(drop);
    let path = evidence.clone();
    let control = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if read_evidence(&path)
                .unwrap_or_default()
                .iter()
                .filter(|record| record.kind == EvidenceKind::ProviderDispatched)
                .count()
                == 3
            {
                actions.send(UserAction::Interrupt).unwrap();
                break;
            }
            assert!(
                Instant::now() < deadline,
                "scheduled compaction never dispatched"
            );
            std::thread::park_timeout(Duration::from_millis(5));
        }
    });
    host.block(async |host| {
        host.run_prompt(item.text.clone(), Some(item.clone()), true, None)
            .await
    })
    .unwrap();
    control.join().unwrap();
    assert_ne!(
        host.opened.locator(),
        source,
        "the paid fold must reach its receipt"
    );
    assert_eq!(
        read_evidence(&evidence)
            .unwrap()
            .iter()
            .filter(|record| record.kind == EvidenceKind::ProviderDispatched)
            .count(),
        3,
        "two seeded turns, exactly one fold, no new root or follow-on"
    );
    assert_eq!(host.role.config.session.pending_queue, [item]);
    assert_eq!(
        host.role.config.session.queue_drain_state,
        SessionQueueDrainState::RestoredPaused
    );
    let observed: Vec<_> = events.try_iter().collect();
    assert!(!observed.iter().any(|event| matches!(
        event,
        HostEvent::PromptAdmitted(_) | HostEvent::TurnLifecycle(_)
    )));
    assert!(
        matches!(observed.iter().rev().find(|event| matches!(event, HostEvent::Status {..})), Some(HostEvent::Status {phase, detail: Some(detail), ..}) if matches!(phase, HostPhase::Idle) && matches!(detail, HostStatusDetail::PromptPreparationStopped))
    );
    assert_eq!(
        observed
            .iter()
            .filter(|event| matches!(event, HostEvent::SetBusy(false)))
            .count(),
        1
    );
    host.block(async |host| host.release().await).unwrap();
}

fn seed_compactable_history(host: &RootActor<'_, TestExtension>) {
    for text in ["older intent", "latest intent"] {
        host.role
            .executor
            .block_on(async {
                host.opened
                    .agent()
                    .unwrap()
                    .prompt(text)
                    .await
                    .unwrap()
                    .result()
                    .await
                    .unwrap()
            })
            .unwrap();
    }
}

#[test]
fn context_stop_skips_a_due_paid_compaction_and_preserves_the_locator() {
    let root = tempfile::tempdir().unwrap();
    let (config, evidence) = compacting_config(root.path());
    let (actions, receiver) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (wire, _events) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(wire),
        None,
    )
    .unwrap();
    seed_compactable_history(&host);
    let source = host.opened.locator();
    let item = host
        .role
        .config
        .session
        .enqueue_live("p".repeat(50_000))
        .unwrap();
    host.role
        .config
        .store
        .save(&mut host.role.config.session)
        .unwrap();
    host.role.prep_hooks.called.clear();
    host.role.prep_hooks.hook = Some((
        preparation::Stage::Context,
        Box::pin(async move {
            actions.send(UserAction::Interrupt).unwrap();
        }),
    ));
    host.block(async |host| {
        host.run_prompt(item.text.clone(), Some(item), true, None)
            .await
    })
    .unwrap();
    {
        let calls = &host.role.prep_hooks.called;
        assert!(calls.contains(&preparation::Stage::Context));
        assert!(
            !calls.contains(&preparation::Stage::Compact),
            "stop before scheduled compaction must not enter the workflow, even if its own guard would refuse dispatch"
        );
    }
    assert_eq!(
        host.opened.locator(),
        source,
        "stopping before the fold keeps its source"
    );
    assert_eq!(
        read_evidence(&evidence)
            .unwrap()
            .iter()
            .filter(|record| record.kind == EvidenceKind::ProviderDispatched)
            .count(),
        2,
        "only the two seeded turns may dispatch; no scheduled fold"
    );
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn compaction_error_wins_over_a_deferred_quit_and_keeps_its_pause_cause() {
    let root = tempfile::tempdir().unwrap();
    let (mut config, _) = compacting_config(root.path());
    config.attached_one_shot = true;
    let (actions, receiver) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let previous = crate::hosted::runtime::test_kit::scripted(&config);
    let runtime = previous.runtime.clone();
    config.runtime_factory = Arc::new(crate::hosted::runtime::ScriptedRuntimeFactory {
        rebind_target: previous.rebind_target.clone(),
        runtime: Arc::new(move |role| {
            if role == crate::hosted::runtime::RuntimeRole::Compact {
                actions.send(UserAction::Quit).unwrap();
                Err("injected compaction failure with pending quit".into())
            } else {
                runtime(role)
            }
        }),
        observe: Arc::new(|_, _| {}),
        child_runtime: None,
        profile_route: None,
        rebind_builds: Mutex::new(Vec::new()),
    });
    let (wire, _events) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = RootActor::open_blocking(
        config,
        &receiver,
        crate::hosted::runtime::Sender::over(wire),
        None,
    )
    .unwrap();
    seed_compactable_history(&host);
    let item = host
        .role
        .config
        .session
        .enqueue_live("p".repeat(50_000))
        .unwrap();
    host.role
        .config
        .store
        .save(&mut host.role.config.session)
        .unwrap();
    let mut invocation = crate::hosted::runtime::oneshot::OneShotState {
        attempted: true,
        result: None,
        run: None,
    };
    host.block(async |host| {
        host.run_prompt(item.text.clone(), Some(item), true, Some(&mut invocation))
            .await
    })
    .unwrap();
    let error = invocation
        .result
        .unwrap()
        .expect_err("compaction error is not an interrupted one-shot");
    assert!(error.message().contains("injected compaction failure"));
    let intents = host
        .role
        .config
        .store
        .load_intents(&host.role.config.session.id)
        .unwrap();
    assert!(matches!(&intents.pause_causes.last().unwrap().value,
        sessions::projector::HostPauseCause::UnrecordedRefusal {reason} if reason.contains("injected compaction failure")));
    assert!(
        matches!(
            host.block(async |host| host.next_prompt(None).await)
                .unwrap(),
            HostStep::Quit
        ),
        "idle still observes the deferred quit"
    );
    host.block(async |host| host.release().await).unwrap();
}
